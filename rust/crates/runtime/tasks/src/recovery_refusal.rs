//! The refused-node set: a node whose recorded failure was an upstream refusal takes no pass and no resume until a
//! manual retry or a successful run of the node clears it. The set is the boot marker's `refused_sessions`, and every change writes it through to that
//! marker, so the next boot reads it.

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::Context;
use charliebot_agents::upstream_refusal::is_upstream_refusal_error;
use charliebot_store::metadata::UtcDateTime;

use crate::boot_marker::{read_boot_recovery_marker, write_boot_recovery_marker};
use crate::execution::TaskExecutionAdapter;

/// The refused-node set this process holds, the boot marker's `refused_sessions`. Each change is written through to the
/// marker, so a later boot reads it; the set's lock is held across every marker write, so no write drops another's
/// change.
impl TaskExecutionAdapter {
  /// Whether the node's recorded failure is an upstream refusal.
  pub(crate) fn is_refused_node(&self, session_id: &str) -> bool {
    self
      .recovery
      .refused_nodes
      .lock()
      .expect("refused node set is not poisoned")
      .contains(session_id)
  }

  /// Replace the set with the boot marker's at the start of a boot pass, and empty the failed set the pass fills.
  pub(crate) fn replace_refused_nodes(&self, refused: BTreeSet<String>) {
    self.recovery.failed_nodes.lock().expect("failed node set is not poisoned").clear();
    *self.recovery.refused_nodes.lock().expect("refused node set is not poisoned") = refused;
  }

  /// Record a failed node pass: return true when its text is an upstream refusal, which the node's next boot skips.
  pub(crate) fn record_node_failure(&self, session_id: &str, text: &str) -> anyhow::Result<bool> {
    if !is_upstream_refusal_error(text) {
      return Ok(false);
    }
    self.refuse_node(session_id)?;
    Ok(true)
  }

  /// Record that a failed resume's error is an upstream refusal. Another error leaves the node unrecorded.
  pub(crate) fn record_resume_refusal(
    &self,
    session_id: &str,
    run_id: &str,
    error: &anyhow::Error,
  ) {
    if is_upstream_refusal_error(&format!("{error:#}"))
      && let Err(record_error) = self.refuse_node(session_id)
    {
      tracing::error!(
        target: "charliebot_tasks",
        session_id,
        run_id,
        error = %record_error,
        "task_upstream_refusal_record_failed"
      );
    }
  }

  /// Skip a refused node's resume and log one skip event.
  pub(crate) fn skip_refused_resume(&self, session_id: &str, run_id: &str) -> bool {
    if !self.is_refused_node(session_id) {
      return false;
    }
    let key = (session_id.to_string(), run_id.to_string());
    self.recovery.resume_follows.lock().expect("resume follow set is not poisoned").remove(&key);
    tracing::info!(target: "charliebot_tasks", session_id, run_id, "task_resume_skipped_refused");
    true
  }

  /// Clear a node's refusal, so its next resume and its next boot pass run it again. A manual retry calls this once its
  /// run is created, and a successful run of the node calls it when it finishes.
  pub fn clear_upstream_refusal(&self, session_id: &str) -> anyhow::Result<()> {
    let mut refused = self.recovery.refused_nodes.lock().expect("refused node set is not poisoned");
    if refused.remove(session_id) {
      self.write_refused_through(&refused)?;
    }
    Ok(())
  }

  /// Write a finished boot pass's marker, with the failed and refused sets this process holds.
  pub(crate) fn write_pass_marker(
    &self,
    home: &Path,
    pass_started_at: UtcDateTime,
  ) -> anyhow::Result<()> {
    let refused = self.recovery.refused_nodes.lock().expect("refused node set is not poisoned");
    let failed = self.recovery.failed_nodes.lock().expect("failed node set is not poisoned");
    write_boot_recovery_marker(home, pass_started_at, &failed, &refused)
  }

  /// Record a failed node pass for the next boot.
  pub(crate) fn mark_failed_node(&self, session_id: &str) {
    let mut failed = self.recovery.failed_nodes.lock().expect("failed node set is not poisoned");
    failed.insert(session_id.to_string());
  }

  /// Drop a node whose retry succeeded from the failed set, and from the marker on disk when it names it.
  pub(crate) fn clear_failed_node(&self, session_id: &str) -> anyhow::Result<()> {
    // The refused set's lock serializes every marker write.
    let refused = self.recovery.refused_nodes.lock().expect("refused node set is not poisoned");
    self.recovery.failed_nodes.lock().expect("failed node set is not poisoned").remove(session_id);
    let cfg =
      self.features.config.get().context("reading the configuration for the boot marker")?;
    if let Some(mut marker) = read_boot_recovery_marker(&cfg.charliebot_home)?
      && marker.failed_sessions.remove(session_id)
    {
      write_boot_recovery_marker(
        &cfg.charliebot_home,
        marker.pass_started_at,
        &marker.failed_sessions,
        &refused,
      )?;
    }
    Ok(())
  }

  /// Record that a node's failure is an upstream refusal. A change is written through to the boot marker; a boot whose
  /// pass has not written a marker yet leaves the write to that pass's end.
  fn refuse_node(&self, session_id: &str) -> anyhow::Result<()> {
    let mut refused = self.recovery.refused_nodes.lock().expect("refused node set is not poisoned");
    if refused.insert(session_id.to_string()) {
      self.write_refused_through(&refused)?;
    }
    Ok(())
  }

  /// Write the refused set through to the boot marker when one exists, keeping the marker's pass start and failed set.
  fn write_refused_through(&self, refused: &BTreeSet<String>) -> anyhow::Result<()> {
    let cfg =
      self.features.config.get().context("reading the configuration for the boot marker")?;
    if let Some(marker) = read_boot_recovery_marker(&cfg.charliebot_home)? {
      write_boot_recovery_marker(
        &cfg.charliebot_home,
        marker.pass_started_at,
        &marker.failed_sessions,
        refused,
      )?;
    }
    Ok(())
  }
}

/// Test hooks over the refused-node state (feature `test-hooks`): an injected failure stands in for a backend's answer.
#[cfg(feature = "test-hooks")]
impl TaskExecutionAdapter {
  /// Make the session's node passes and resume calls fail with `text`, or stop failing them when `text` is None.
  pub fn inject_failure_for_test(&self, session_id: &str, text: Option<&str>) {
    let mut injected =
      self.recovery.injected_failures.lock().expect("injected failure set is not poisoned");
    match text {
      Some(text) => injected.errors.insert(session_id.to_string(), text.to_string()),
      None => injected.errors.remove(session_id),
    };
  }

  /// The node passes and resume calls that the session's injected failure has answered.
  pub fn injected_failure_hits_for_test(&self, session_id: &str) -> usize {
    let injected =
      self.recovery.injected_failures.lock().expect("injected failure set is not poisoned");
    injected.hits.get(session_id).copied().unwrap_or(0)
  }

  /// Fail a node pass or resume call with the session's injected text, if one is set.
  pub(crate) fn fail_if_injected_for_test(&self, session_id: &str) -> anyhow::Result<()> {
    let mut injected =
      self.recovery.injected_failures.lock().expect("injected failure set is not poisoned");
    let Some(text) = injected.errors.get(session_id).cloned() else {
      return Ok(());
    };
    *injected.hits.entry(session_id.to_string()).or_default() += 1;
    Err(anyhow::anyhow!(text))
  }
}
