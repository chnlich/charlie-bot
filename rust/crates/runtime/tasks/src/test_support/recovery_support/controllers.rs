use std::collections::HashMap;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::Arc;

use charliebot_core::config::CharlieBotConfig;
use charliebot_core::event_types;
use charliebot_services::HookError;
use charliebot_services::RuntimeHooks;
use charliebot_services::sequence::{
  QuotaFailure, SequenceBinding, SequenceController, SequenceTree,
};
use charliebot_store::metadata::{SessionMetadata, UtcDateTime};
use charliebot_store::run_records;
use charliebot_store::run_records::RunRecord;
use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

/// The sequence kind of the synthetic loop controller, and the name of its state marker in the child's session
/// directory.
pub const LOOP_KIND: &str = "synthetic-loop";
pub const LOOP_MARKER: &str = "synthetic-loop.json";

/// The loop's close step: the child closes with `outcome` and one report carrying `summary` and `result_refs`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LoopClose {
  pub outcome: String,
  pub summary: String,
  pub result_refs: Vec<String>,
}

/// The loop's durable state. `status` is the loop's own state: a `running` loop is marked `interrupted` by the boot
/// pass. `close` is the close the loop is owed once none of its iterations is launched.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LoopMarker {
  pub status: String,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub close: Option<LoopClose>,
}

/// The test sequence controller (`sequence_controllers.SequenceController`). It owns the marker file of each loop child
/// and nothing else, so the startup pass's sequence step and its run replays are the only code under test.
pub struct SyntheticLoop;

impl SyntheticLoop {
  /// The close step (`close_ended_loop_child`): a child that is open, has no close fact yet, and has no launched
  /// iteration in flight closes with its owed outcome. Queued iterations get a stop request first, so they never block
  /// the close.
  async fn close_if_due(child_id: &str, tree: &dyn SequenceTree) -> anyhow::Result<bool> {
    let Some(marker) = read_marker_at(tree.config(), child_id)? else {
      return Ok(false);
    };
    let Some(close) = marker.close else {
      return Ok(false);
    };
    if tree.task_state(child_id)? != "open" {
      return Ok(false);
    }
    let events = tree.load_events_sync(child_id)?;
    if events.iter().any(|event| {
      event.get("type").and_then(charliebot_store::compact::CompactValue::as_str)
        == Some(event_types::TASK_CLOSED)
    }) {
      return Ok(false);
    }
    let runs = tree.list_run_records_sync(child_id)?;
    let terminal = |run_id: &str| tree.terminal_outcome(&events, run_id).is_some();
    if runs.iter().any(|run| run.pid.is_some() && !terminal(&run.id)) {
      return Ok(false);
    }
    for run in &runs {
      if run.pid.is_none()
        && !terminal(&run.id)
        && !run_records::stop_requested_in_events(&events, &run.id, None)
      {
        tree.request_stop(child_id, &run.id, &format!("loop-close:{}", run.id)).await?;
      }
    }
    let evidence = json!({"summary": close.summary, (event_types::RESULT_REFS): close.result_refs, (event_types::RUN_IDS): []});
    tree
      .completion()
      .close_sequence_child(child_id, "synthetic-loop-close", &close.outcome, &evidence)
      .await?;
    Ok(true)
  }
}

impl SequenceController for SyntheticLoop {
  fn sequence_kind(&self) -> &'static str {
    LOOP_KIND
  }

  fn redrive<'a>(
    &'a self,
    _session_id: &'a str,
    _tree: &'a dyn SequenceTree,
  ) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async { Ok(()) })
  }

  fn launch_context<'a>(
    &'a self,
    _meta: &'a SessionMetadata,
    _run: &'a RunRecord,
    _launch_text: &'a str,
  ) -> BoxFuture<'a, anyhow::Result<Option<String>>> {
    Box::pin(async { Ok(None) })
  }

  fn after_run<'a>(
    &'a self,
    session_id: &'a str,
    _run: &'a RunRecord,
    _quota: Option<&'a QuotaFailure>,
    tree: &'a dyn SequenceTree,
  ) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move { SyntheticLoop::close_if_due(session_id, tree).await.map(|_| ()) })
  }

  fn recover_run<'a>(
    &'a self,
    session_id: &'a str,
    _run: &'a RunRecord,
    outcome: Option<&'a str>,
    tree: &'a dyn SequenceTree,
  ) -> BoxFuture<'a, anyhow::Result<bool>> {
    Box::pin(async move {
      if outcome.is_none() {
        return Ok(false);
      }
      SyntheticLoop::close_if_due(session_id, tree).await
    })
  }

  fn reconcile_interrupted<'a>(
    &'a self,
    tree: &'a dyn SequenceTree,
  ) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move {
      let sessions = tree.config().sessions_dir();
      let mut children = std::fs::read_dir(&sessions)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<io::Result<Vec<_>>>()?;
      children.sort();
      for child in children {
        let Some(child_id) = child.file_name().and_then(|name| name.to_str()).map(str::to_string)
        else {
          continue;
        };
        let Some(mut marker) = read_marker_at(tree.config(), &child_id)? else {
          continue;
        };
        if marker.status == "running" {
          marker.status = "interrupted".to_string();
          write_marker_at(tree.config(), &child_id, &marker)?;
        }
        SyntheticLoop::close_if_due(&child_id, tree).await?;
      }
      Ok(())
    })
  }

  fn binding(&self, _session_id: &str) -> Option<Arc<dyn SequenceBinding>> {
    None
  }

  fn owns_session(&self, _meta: &SessionMetadata) -> bool {
    false
  }

  fn listing_fields(
    &self,
    _session_ids: &[String],
    _now: UtcDateTime,
  ) -> HashMap<String, Map<String, Value>> {
    HashMap::new()
  }
}

pub(super) fn register_loop_controller(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.sequence_controller(LOOP_KIND, Arc::new(SyntheticLoop))
}

/// The sequence kind of the probe controller, which stands in for the cron controller. It owns no state: each after-run
/// call appends one line to the session's probe log. Recovery answers as cron does (True for a terminal or unlaunched
/// run) and logs only the calls it answers; a launched, live run is left unlogged.
pub const PROBE_KIND: &str = "synthetic-probe";
const PROBE_LOG: &str = "synthetic-probe.calls";

pub struct SyntheticProbe;

impl SyntheticProbe {
  fn record(cfg: &CharlieBotConfig, session_id: &str, call: &str) -> anyhow::Result<()> {
    let mut log = std::fs::OpenOptions::new()
      .create(true)
      .append(true)
      .open(probe_log_path(cfg, session_id))?;
    writeln!(log, "{call}")?;
    Ok(())
  }
}

impl SequenceController for SyntheticProbe {
  fn sequence_kind(&self) -> &'static str {
    PROBE_KIND
  }

  fn redrive<'a>(
    &'a self,
    _session_id: &'a str,
    _tree: &'a dyn SequenceTree,
  ) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async { Ok(()) })
  }

  fn launch_context<'a>(
    &'a self,
    _meta: &'a SessionMetadata,
    _run: &'a RunRecord,
    _launch_text: &'a str,
  ) -> BoxFuture<'a, anyhow::Result<Option<String>>> {
    Box::pin(async { Ok(None) })
  }

  fn after_run<'a>(
    &'a self,
    session_id: &'a str,
    run: &'a RunRecord,
    _quota: Option<&'a QuotaFailure>,
    tree: &'a dyn SequenceTree,
  ) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move {
      SyntheticProbe::record(tree.config(), session_id, &format!("after_run {}", run.id))
    })
  }

  fn recover_run<'a>(
    &'a self,
    session_id: &'a str,
    run: &'a RunRecord,
    outcome: Option<&'a str>,
    tree: &'a dyn SequenceTree,
  ) -> BoxFuture<'a, anyhow::Result<bool>> {
    Box::pin(async move {
      if outcome.is_none() && run.pid.is_some() {
        return Ok(false);
      }
      let call = format!("recover_run {} {}", run.id, outcome.unwrap_or("none"));
      SyntheticProbe::record(tree.config(), session_id, &call)?;
      Ok(true)
    })
  }

  fn reconcile_interrupted<'a>(
    &'a self,
    _tree: &'a dyn SequenceTree,
  ) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async { Ok(()) })
  }

  fn binding(&self, _session_id: &str) -> Option<Arc<dyn SequenceBinding>> {
    None
  }

  fn owns_session(&self, _meta: &SessionMetadata) -> bool {
    false
  }

  fn listing_fields(
    &self,
    _session_ids: &[String],
    _now: UtcDateTime,
  ) -> HashMap<String, Map<String, Value>> {
    HashMap::new()
  }
}

pub(super) fn register_probe_controller(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.sequence_controller(PROBE_KIND, Arc::new(SyntheticProbe))
}

pub(super) fn probe_log_path(cfg: &CharlieBotConfig, session_id: &str) -> PathBuf {
  cfg.sessions_dir().join(session_id).join(PROBE_LOG)
}

pub(super) fn marker_path(cfg: &CharlieBotConfig, session_id: &str) -> PathBuf {
  cfg.sessions_dir().join(session_id).join(LOOP_MARKER)
}

pub(super) fn read_marker_at(
  cfg: &CharlieBotConfig,
  session_id: &str,
) -> anyhow::Result<Option<LoopMarker>> {
  let path = marker_path(cfg, session_id);
  if !path.is_file() {
    return Ok(None);
  }
  Ok(Some(serde_json::from_str(&std::fs::read_to_string(&path)?)?))
}

pub(super) fn write_marker_at(
  cfg: &CharlieBotConfig,
  session_id: &str,
  marker: &LoopMarker,
) -> anyhow::Result<()> {
  std::fs::write(marker_path(cfg, session_id), serde_json::to_string(marker)?)?;
  Ok(())
}
