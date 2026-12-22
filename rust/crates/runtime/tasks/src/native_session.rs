//! The conversation id that a task run's process writes into its raw log. Every backend type reads it through this
//! module, so a finished run and a running turn name the same conversation.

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
use serde_json::Value;

pub async fn native_session_id(
  features: &FeatureContext,
  raw_path: &Path,
  option: &BackendOption,
) -> anyhow::Result<Option<String>> {
  if !raw_path.is_file() {
    return Ok(None);
  }
  let mut translate = fresh_translate(features, option, raw_path.parent());
  let raw_path = raw_path.to_path_buf();
  tokio::task::spawn_blocking(move || {
    let raw = File::open(&raw_path)
      .with_context(|| format!("reading raw run log {}", raw_path.display()))?;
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
  })
  .await
  .context("joining native session id reader")?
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
