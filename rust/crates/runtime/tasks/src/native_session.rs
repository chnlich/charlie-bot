//! The conversation id of a task run. Every backend type reads it through this module, so a finished run and a running
//! turn name the same conversation.

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::sync::Arc;

use anyhow::Context;
use charliebot_agents::backend_types;
use charliebot_core::config::BackendOption;
use charliebot_core::event_types;
use charliebot_core::text_repr;
use charliebot_services::backend::LaunchArgs;
use charliebot_services::hooks::FeatureContext;
use charliebot_store::run_event_scan;
use charliebot_store::run_records;
use serde_json::Value;

/// The id that the run's raw log names, else the one of the run's last `session_attached` event. A resumed process may
/// name none: Devin's `session/load` answer carries no id, and only the live translator knew the one it loaded. `None`
/// when the run never attached to a conversation.
pub async fn native_session_id(
  features: &FeatureContext,
  raw_path: &Path,
  option: &BackendOption,
) -> anyhow::Result<Option<String>> {
  let translate = fresh_translate(features, option, raw_path.parent());
  let raw_path = raw_path.to_path_buf();
  tokio::task::spawn_blocking(move || {
    if let Some(session_id) = raw_log_session_id(&raw_path, translate)? {
      return Ok(Some(session_id));
    }
    attached_session_id(&raw_path.with_file_name(run_records::RUN_EVENTS_NAME))
  })
  .await
  .context("joining native session id reader")?
}

fn raw_log_session_id(
  raw_path: &Path,
  mut translate: Box<dyn FnMut(Value) -> anyhow::Result<Vec<Value>> + Send>,
) -> anyhow::Result<Option<String>> {
  if !raw_path.is_file() {
    return Ok(None);
  }
  let raw =
    File::open(raw_path).with_context(|| format!("reading raw run log {}", raw_path.display()))?;
  for line in BufReader::new(raw).split(b'\n') {
    let line = line.with_context(|| format!("reading raw run log {}", raw_path.display()))?;
    for event in charliebot_agents::transport::recovery::parse_raw_lines(&line) {
      if event.get("type").and_then(Value::as_str) == Some("system")
        && event.get("subtype").and_then(Value::as_str) == Some("init")
        && let Some(session_id) = event.get("session_id")
      {
        return Ok(Some(text_repr::value_str(session_id)));
      }
      for translated in translate(event)? {
        if translated.get("type").and_then(Value::as_str) == Some(event_types::SESSION_ATTACHED)
          && let Some(session_id) = translated.get("session_id")
        {
          return Ok(Some(text_repr::value_str(session_id)));
        }
      }
    }
  }
  Ok(None)
}

/// A missing events log has no events, so it gives no id.
fn attached_session_id(events_path: &Path) -> anyhow::Result<Option<String>> {
  let (session_id, _) = run_event_scan::visit_events_from_end(
    events_path,
    &[event_types::SESSION_ATTACHED],
    |event| {
      if event.get("type").and_then(Value::as_str) != Some(event_types::SESSION_ATTACHED) {
        return None;
      }
      event
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
    },
  )?;
  Ok(session_id)
}

pub fn fresh_translate(
  features: &FeatureContext,
  option: &BackendOption,
  log_dir: Option<&Path>,
) -> Box<dyn FnMut(Value) -> anyhow::Result<Vec<Value>> + Send> {
  let cfg = match features.config.get() {
    Ok(cfg) => cfg,
    Err(error) => {
      tracing::warn!(target: "charliebot_tasks", backend = %option.id, error = %error, "task_run_translate_unresolved");
      return Box::new(|event| Ok(vec![event]));
    }
  };
  let launch = LaunchArgs { log_dir: log_dir.map(Path::to_path_buf), ..LaunchArgs::default() };
  match backend_types::build_backend(Arc::clone(&features.hooks), option, &cfg, launch) {
    Ok(built) => {
      match crate::midturn_delivery::translator_from_backend(built.backend.as_ref(), log_dir) {
        Ok(translate) => translate,
        Err(error) => {
          tracing::warn!(target: "charliebot_tasks", backend = %option.id, error = %error, "task_run_translate_unresolved");
          Box::new(|event| Ok(vec![event]))
        }
      }
    }
    Err(error) => {
      tracing::warn!(target: "charliebot_tasks", backend = %option.id, error = %error, "task_run_translate_unresolved");
      Box::new(|event| Ok(vec![event]))
    }
  }
}
