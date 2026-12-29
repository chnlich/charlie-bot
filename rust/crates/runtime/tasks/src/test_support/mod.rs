//! The task-execution stack that this crate's integration tests and `charliebot-improve`'s port tests run against.
//!
//! A test-only crate cannot share files by relative path without hiding the dependency from Cargo, so this module is a
//! library surface behind the `test-fixtures` feature. A production build leaves the feature off and compiles neither
//! module.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::to_bytes;
use axum::http::StatusCode;
use axum::response::Response;
use charliebot_agents::backend_pool::{BackendPool, build_pool};
use charliebot_agents::quota_ledger::QuotaLedger;
use charliebot_agents::slot_reservation::ReservationTable;
use charliebot_agents::usage::SessionUsage;
use charliebot_services::{FeatureContext, RuntimeHooks};
use charliebot_store::metadata::UtcDateTime;
use futures_util::future::BoxFuture;
use serde_json::Value;

use crate::completion::{PendingTriggerCancel, PendingTriggerCancelOutcome};
use crate::task_runtime::TaskRuntime;

pub mod empty_memory;
mod passing_taste;
pub mod plan_registry;
pub mod process_guard;
pub mod recovery_support;
pub mod status_holds;
mod synthetic_outputs;

/// The pending-trigger owner of a test stack whose workers hold no triggers. The trigger crate depends on this crate,
/// so a test here cannot register the real owner; the stand-in answers the cancel with no trigger cancelled.
pub struct NoPendingTriggers;

impl PendingTriggerCancel for NoPendingTriggers {
  fn cancel_pending<'a>(
    &'a self,
    _session_id: &'a str,
  ) -> BoxFuture<'a, PendingTriggerCancelOutcome> {
    Box::pin(async { PendingTriggerCancelOutcome::default() })
  }
}

/// The task objects over `features`, with the completion cancelling through `NoPendingTriggers`.
pub fn task_runtime_over(features: Arc<FeatureContext>) -> Arc<TaskRuntime> {
  task_runtime_with_triggers(features, Arc::new(NoPendingTriggers))
}

/// The task objects over `features`, built as the server's wiring builds them: the pool over the hooks, the session
/// usage owner, and `TaskRuntime::build`. The completion cancels through `triggers`.
pub fn task_runtime_with_triggers(
  features: Arc<FeatureContext>,
  triggers: Arc<dyn PendingTriggerCancel>,
) -> Arc<TaskRuntime> {
  let home = features.config.get().expect("the fixture config loads").charliebot_home.clone();
  let pool = build_pool(&home, Arc::clone(&features.hooks), false);
  let usage = Arc::new(SessionUsage::new(
    Arc::clone(&features.config),
    Arc::clone(&features.store),
    Arc::clone(&features.hooks),
  ));
  let tasks = Arc::new(TaskRuntime::build(features, pool, usage));
  tasks.completion.set_trigger_owner(triggers);
  tasks
}

/// A pending-trigger owner whose cancel fails, as a trigger store that cannot save a record does: no trigger is
/// cancelled, and the failure is the one line of the outcome.
pub struct FailingPendingTriggers;

impl PendingTriggerCancel for FailingPendingTriggers {
  fn cancel_pending<'a>(
    &'a self,
    _session_id: &'a str,
  ) -> BoxFuture<'a, PendingTriggerCancelOutcome> {
    Box::pin(async {
      PendingTriggerCancelOutcome {
        cancelled: Vec::new(),
        failures: vec!["synthetic trigger store refused the cancel".to_string()],
      }
    })
  }
}

/// The repo a test stack serves through `RepoRoot`: every top-level entry of `repo` linked into `home/checkout`
/// except `hooks`, which a fresh directory replaces with an empty turn-end check list, so a turn's checkpoint runs
/// none of the served repo's checks.
pub fn served_checkout(repo: &Path, home: &Path) -> anyhow::Result<PathBuf> {
  let checkout = home.join("checkout");
  std::fs::create_dir_all(&checkout)?;
  for entry in std::fs::read_dir(repo)? {
    let entry = entry?;
    if entry.file_name() == "hooks" {
      continue;
    }
    let link = checkout.join(entry.file_name());
    if !link.exists() {
      std::os::unix::fs::symlink(entry.path(), link)?;
    }
  }
  std::fs::create_dir_all(checkout.join("hooks"))?;
  std::fs::write(checkout.join("hooks/turn_end.json"), "[]")?;
  Ok(checkout)
}

/// Writes the synthetic operator's access key to the home's credentials file. Run-token signing reads
/// it, and every agent environment is built from a run token: a fresh run and a relaunched worker run
/// both need it, so each test stack writes it before its first launch.
pub fn write_access_key_file(
  cfg: &charliebot_core::config::CharlieBotConfig,
) -> anyhow::Result<()> {
  std::fs::write(cfg.credentials_file(), "charliebot:\n  access_key: synthetic-access-key\n")?;
  Ok(())
}

/// A pool on a fresh home; these tests never record a member out, so the home needs no state file.
pub fn test_pool() -> Arc<BackendPool> {
  let home = tempfile::tempdir().unwrap();
  Arc::new(BackendPool::new(
    Arc::new(RuntimeHooks::new()),
    Arc::new(QuotaLedger::open(home.path())),
    Arc::new(ReservationTable::new(true)),
  ))
}

/// The instant `minutes` before now: the last request of a session restarted that long after it.
pub fn minutes_ago(minutes: i64) -> UtcDateTime {
  UtcDateTime::from(UtcDateTime::now().into_inner() - time::Duration::minutes(minutes))
}

/// `value` as UTF-16 little-endian JSON bytes with a byte-order mark.
pub fn utf16le_json(value: &str) -> Vec<u8> {
  let mut bytes = vec![0xFF, 0xFE];
  for unit in value.encode_utf16() {
    bytes.extend_from_slice(&unit.to_le_bytes());
  }
  bytes
}

/// The body of `response` as JSON.
pub async fn response_json(response: Response) -> Value {
  let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
  serde_json::from_slice(&bytes).unwrap()
}

/// Asserts that `response` is a 422 whose first error has `error_type` at `location`.
pub async fn assert_validation(response: Response, error_type: &str, location: Value) {
  assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
  let body = response_json(response).await;
  assert_eq!(body["detail"][0]["type"], error_type);
  assert_eq!(body["detail"][0]["loc"], location);
}
