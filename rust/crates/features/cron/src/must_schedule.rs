//! The must-schedule check: each scheduled handler that its package declares must be scheduled has a cron task naming it,
//! once this instance has had one.
//!
//! The declaration sits with the handler's package (`RuntimeHooks::must_be_scheduled`). A cron file names a handler through
//! its `handler` key, and a file with `enabled: false` names it too: leaving a task disabled is the operator's explicit
//! choice. The check reads the `handler` value of every cron file, so a file the loader refuses still counts for its
//! handler; the loader reports that file on its own.
//!
//! An instance that never had a cron task for a handler gets no report about it. Each server start records, in the home's
//! state, the must-be-scheduled handlers that a cron file names; a recorded handler that no cron file names later is the
//! report.

use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::path::Path;

use anyhow::Context;
use charliebot_core::config::CharlieBotConfig;
use charliebot_core::fsutil::atomic_write_text_renamed;
use charliebot_core::home::{cron_handlers_seen_path, state_dir};
use charliebot_services::RuntimeHooks;
use charliebot_services::hooks::FeatureContext;
use serde_json::Value;

use crate::loader::{cron_dir, read_task_file};
use crate::scheduler::CronScheduler;

/// `Ok` when every recorded handler still has a cron file that names it; otherwise an error that names each recorded
/// handler no cron file names, and the directory that the file belongs in. Reads the record and writes nothing.
pub fn check(registry: &RuntimeHooks, cfg: &CharlieBotConfig) -> Result<(), String> {
  let directory = cron_dir(cfg);
  let named = named_handlers(&directory).map_err(|error| format!("{error:#}"))?;
  let recorded = recorded_handlers(cfg).map_err(|error| format!("{error:#}"))?;
  let missing: Vec<&str> = registry
    .must_scheduled_handler_names()
    .filter(|name| recorded.contains(*name) && !named.contains(*name))
    .collect();
  if missing.is_empty() {
    return Ok(());
  }
  Err(format!(
    "scheduled handler {} must have a cron task that names it, because this instance had one at an earlier start: add \
     a file under {} with `handler: <name>` (`enabled: false` also names it)",
    missing.iter().map(|name| format!("`{name}`")).collect::<Vec<_>>().join(", "),
    directory.display()
  ))
}

/// The server-start report of a recorded handler that no cron task names. The record is updated first, so a handler
/// named now is recorded for later starts. The problem is logged as an error and posted to the bound session of each
/// enabled task, and the start goes on.
pub(crate) async fn report_at_start(scheduler: &CronScheduler, features: &FeatureContext) {
  let cfg = match features.config.get() {
    Ok(cfg) => cfg,
    Err(error) => {
      tracing::error!(error = %format!("{error:#}"), "cron_must_schedule_check_error");
      let message = format!("the must-schedule check could not run at server start: {error:#}");
      scheduler.post_to_bound_sessions(&message).await;
      return;
    }
  };
  if let Err(problem) = record_named(&features.hooks, &cfg) {
    tracing::error!(problem = %problem, "cron_must_schedule_check_error");
    let message = format!("the must-schedule check could not run at server start: {problem}");
    scheduler.post_to_bound_sessions(&message).await;
    return;
  }
  let Err(problem) = check(&features.hooks, &cfg) else {
    return;
  };
  tracing::error!(problem = %problem, "cron_must_schedule_missing");
  let message = format!("the server start found a scheduled handler with no cron task: {problem}");
  scheduler.post_to_bound_sessions(&message).await;
}

/// Adds each must-be-scheduled handler that a cron file names now to the home's record, and writes the record.
fn record_named(registry: &RuntimeHooks, cfg: &CharlieBotConfig) -> Result<(), String> {
  let named = named_handlers(&cron_dir(cfg)).map_err(|error| format!("{error:#}"))?;
  let mut recorded = recorded_handlers(cfg).map_err(|error| format!("{error:#}"))?;
  recorded.extend(
    registry
      .must_scheduled_handler_names()
      .filter(|name| named.contains(*name))
      .map(str::to_string),
  );
  let path = cron_handlers_seen_path(&cfg.charliebot_home);
  let text = serde_json::to_string_pretty(&recorded).map_err(|error| format!("{error:#}"))?;
  std::fs::create_dir_all(state_dir(&cfg.charliebot_home))
    .and_then(|()| atomic_write_text_renamed(&path, &text))
    .map_err(|error| format!("writing {}: {error}", path.display()))
}

/// The handlers that earlier server starts recorded. A home with no record has none.
fn recorded_handlers(cfg: &CharlieBotConfig) -> anyhow::Result<BTreeSet<String>> {
  let path = cron_handlers_seen_path(&cfg.charliebot_home);
  match std::fs::read_to_string(&path) {
    Ok(text) => serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display())),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(BTreeSet::new()),
    Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
  }
}

/// The `handler` values that the cron files in `directory` name, each file read as the loader reads it. A missing
/// directory names none.
fn named_handlers(directory: &Path) -> anyhow::Result<BTreeSet<String>> {
  let mut named = BTreeSet::new();
  let entries = match std::fs::read_dir(directory) {
    Ok(entries) => entries,
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(named),
    Err(error) => return Err(error).with_context(|| format!("listing {}", directory.display())),
  };
  for entry in entries {
    let path = entry.with_context(|| format!("listing {}", directory.display()))?.path();
    let file_name = path.file_name().and_then(|name| name.to_str()).unwrap_or_default();
    if !path.is_file() || !file_name.ends_with(".yaml") || file_name.starts_with('.') {
      continue;
    }
    let task = read_task_file(&path).map_err(|error| anyhow::anyhow!("{error}"))?;
    if let Some(handler) = task.get("handler").and_then(Value::as_str) {
      named.insert(handler.to_string());
    }
  }
  Ok(named)
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;

  use serde_json::json;

  use super::*;
  use crate::test_support::{feature_context, write_task};

  /// A registry in which `synthetic_handler` is a scheduled handler that its package declares must be scheduled.
  fn declaring_registry() -> RuntimeHooks {
    let mut registry = RuntimeHooks::new();
    registry
      .install_package("test.must_schedule", |registry| {
        registry.scheduled_handler("synthetic_handler", |_features, _args| {
          Box::pin(async { Ok("ok".to_string()) })
        })?;
        registry.must_be_scheduled("synthetic_handler")
      })
      .unwrap();
    registry
  }

  #[test]
  fn a_fresh_home_with_no_cron_file_for_a_handler_is_no_error() {
    let (home, tasks) = feature_context();
    let features = Arc::clone(&tasks.features);
    let cfg = features.config.get().unwrap();
    check(&declaring_registry(), &cfg)
      .expect("an instance that never had the task is not told of it");
    assert!(!cron_handlers_seen_path(home.path()).exists(), "the check writes no record");
  }

  #[test]
  fn a_handler_an_earlier_start_named_with_no_cron_file_now_fails_and_names_it() {
    let (home, tasks) = feature_context();
    let features = Arc::clone(&tasks.features);
    let cfg = features.config.get().unwrap();
    let file = write_task(
      home.path(),
      "gone",
      &json!({"cron": "0 9 * * *", "handler": "synthetic_handler"}),
    );
    record_named(&declaring_registry(), &cfg).expect("the start records the named handler");
    std::fs::remove_file(&file).unwrap();
    let error =
      check(&declaring_registry(), &cfg).expect_err("the recorded handler has no cron file now");
    assert!(error.contains("`synthetic_handler`"), "{error}");
    assert!(error.contains("handler: <name>"), "{error}");
    assert!(error.contains(&home.path().display().to_string()), "the directory is named: {error}");
  }

  #[test]
  fn a_disabled_cron_file_still_names_the_handler() {
    let (home, tasks) = feature_context();
    let features = Arc::clone(&tasks.features);
    write_task(
      home.path(),
      "disabled",
      &json!({"cron": "0 9 * * *", "handler": "synthetic_handler", "enabled": false}),
    );
    let cfg = features.config.get().unwrap();
    record_named(&declaring_registry(), &cfg).expect("the start records the named handler");
    check(&declaring_registry(), &cfg).expect("an operator-disabled task names its handler");
  }

  #[test]
  fn an_enabled_cron_file_names_the_handler() {
    let (home, tasks) = feature_context();
    let features = Arc::clone(&tasks.features);
    write_task(
      home.path(),
      "enabled",
      &json!({"cron": "0 9 * * *", "handler": "synthetic_handler"}),
    );
    let cfg = features.config.get().unwrap();
    record_named(&declaring_registry(), &cfg).expect("the start records the named handler");
    check(&declaring_registry(), &cfg).expect("a scheduled task names its handler");
  }

  #[test]
  fn a_handler_that_no_package_declares_needs_no_cron_file() {
    let (home, tasks) = feature_context();
    let features = Arc::clone(&tasks.features);
    let cfg = features.config.get().unwrap();
    let mut registry = RuntimeHooks::new();
    registry
      .install_package("test.plain", |registry| {
        registry.scheduled_handler("synthetic_handler", |_features, _args| {
          Box::pin(async { Ok("ok".to_string()) })
        })
      })
      .unwrap();
    write_task(home.path(), "gone", &json!({"cron": "0 9 * * *", "handler": "synthetic_handler"}));
    record_named(&registry, &cfg).expect("the start records nothing for an undeclared handler");
    check(&registry, &cfg).expect("only a declared handler needs a cron file");
  }
}
