//! The chat-thread archive-mode config, the policy values a binding writes, and the server-start reconcile.

use std::sync::Arc;

use anyhow::Context;

use charliebot_core::config::{CharlieBotConfig, ConfigError};
use charliebot_core::utc_datetime::UtcDateTime;
use charliebot_services::lifespan::spawn_after_port;
use charliebot_services::thread_origin::platform_of;
use charliebot_services::{FeatureContext, HookError, RuntimeHooks};
use charliebot_store::archive_alignment::{ArchiveAlignment, UnalignedModes};
use charliebot_store::metadata::{SessionMetadata, SessionStatus};
use charliebot_store::{Store, StoreError, StoreResult};
use charliebot_tasks::session_archive::{self, ArchiveMode};
use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};

use crate::config::{configured_mode, section};

/// The creation values of the session archive slot for one newly bound thread.
pub fn create_values(
  config: &CharlieBotConfig,
  observed_at: UtcDateTime,
) -> StoreResult<Map<String, Value>> {
  session_archive::create_slot_values(configured_mode(config).as_str(), Some(observed_at))
}

/// The full creation slot values of one newly bound thread: its platform origin beside the configured archive policy.
pub fn creation_slot_values(
  features: &FeatureContext,
  origin_field: &str,
  origin: Value,
) -> StoreResult<Map<String, Value>> {
  let config = features.config.get().map_err(config_error)?;
  let mut values = Map::from_iter([(origin_field.to_string(), origin)]);
  values.extend(create_values(&config, UtcDateTime::now())?);
  Ok(values)
}

fn config_error(error: ConfigError) -> StoreError {
  StoreError::new(error.to_string())
}

/// Write the configured archive policy onto one existing thread session under the archive commit lock. This binding
/// observation becomes its latest inbound time.
pub async fn write_binding_policy(
  features: &FeatureContext,
  session_id: &str,
) -> StoreResult<Option<SessionMetadata>> {
  let config = features.config.get().map_err(config_error)?;
  let guard = features.store.control_lock().await;
  session_archive::write_fields_locked(
    &features.store,
    &guard,
    session_id,
    configured_mode(&config).as_str(),
    Some(UtcDateTime::now()),
  )
  .await
}

/// Record one admitted inbound thread message time under the tree-wide control lock.
///
/// The lock first rechecks the persisted open state of the session and its ancestry, so an archive committed first
/// makes the follow skip rather than writing activity into a closed subtree.
pub async fn record_inbound(features: &FeatureContext, session_id: &str) -> StoreResult<bool> {
  session_archive::checkpoint(session_archive::point::FOLLOW_BEFORE_ADMISSION, session_id).await;
  let guard = features.store.control_lock().await;
  let meta = features
    .store
    .load_meta(session_id)
    .await?
    .ok_or_else(|| StoreError::not_found(format!("session {session_id} not found")))?;
  if meta.status == SessionStatus::Archived || features.store.archived_of_fresh(session_id)? {
    return Ok(false);
  }
  session_archive::write_inbound_locked(&features.store, &guard, session_id, UtcDateTime::now())
    .await?;
  features.store.refresh_tree_index_input(session_id)?;
  Ok(true)
}

/// Reconcile every stored thread session, active and archived, to the configured archive mode. Returns `false` when a
/// stop request ended it first.
///
/// It runs beside live traffic. A session that is bound or receives a message after the reconcile began keeps the
/// values that write gave it, and each rewrite checks the session again under the archive lock. A session that first
/// becomes `ttl` without an inbound time starts its clock at this reconcile. The step is permanent rather than a
/// one-time migration: a config edit followed by a restart aligns the stored sessions again.
pub async fn reconcile(features: &FeatureContext) -> anyhow::Result<bool> {
  let began = UtcDateTime::now();
  let config = features.config.get()?;
  let mode = configured_mode(&config);
  let store = Arc::clone(&features.store);
  let (aligned, stale) = tokio::task::spawn_blocking(move || stale_thread_sessions(&store, mode))
    .await
    .context("the thread session read ended early")??;
  let mut rewritten = 0usize;
  for session_id in stale {
    if features.services.startup_stop.is_cancelled() {
      return Ok(false);
    }
    session_archive::checkpoint(session_archive::point::RECONCILE_BEFORE_WRITE, &session_id).await;
    let guard = features.store.control_lock().await;
    let Some(meta) = features.store.read_metadata_fresh(&session_id)? else { continue };
    if session_archive::inbound_at_of(&meta)?.is_some_and(|inbound| inbound >= began)
      || stored_fields_match(&meta, mode)?
    {
      continue;
    }
    session_archive::write_fields_locked(&features.store, &guard, &session_id, mode.as_str(), None)
      .await?;
    features.store.refresh_tree_index_input(&session_id)?;
    rewritten += 1;
  }
  tracing::info!(
    archive_mode = mode.as_str(),
    sessions = aligned,
    rewritten,
    "thread_archive_policy_reconciled"
  );
  Ok(true)
}

/// Whether the reconcile aligns the session: every thread session, and no other.
fn is_reconciled(meta: &SessionMetadata) -> bool {
  platform_of(meta).is_some()
}

/// The number of thread sessions, and the ids of those whose fields in memory differ from `mode`.
fn stale_thread_sessions(store: &Store, mode: ArchiveMode) -> StoreResult<(usize, Vec<String>)> {
  let mut threads = 0usize;
  let mut stale = Vec::new();
  for meta in store.session_metas_in_memory()? {
    if !is_reconciled(&meta) {
      continue;
    }
    threads += 1;
    if !stored_fields_match(&meta, mode)? {
      stale.push(meta.id.clone());
    }
  }
  Ok((threads, stale))
}

/// Whether the stored archive fields already hold the values a write for `mode` would set, so that write would change
/// no byte. A field the session does not store yet differs from the configuration.
fn stored_fields_match(meta: &SessionMetadata, mode: ArchiveMode) -> StoreResult<bool> {
  let inbound = match session_archive::inbound_at_of(meta)? {
    Some(time) => json!(time.to_str()),
    // A ttl session without an inbound time starts its clock at this write.
    None if mode == ArchiveMode::Ttl => return Ok(false),
    None => Value::Null,
  };
  Ok(
    meta.extra(session_archive::MODE_FIELD) == Some(&json!(mode.as_str()))
      && meta.extra(session_archive::INBOUND_FIELD) == Some(&inbound),
  )
}

/// The registered server-start step. It marks the stored modes unaligned before the port opens, and reconciles them
/// after it.
pub fn reconcile_step(features: Arc<FeatureContext>) -> BoxFuture<'static, anyhow::Result<()>> {
  Box::pin(async move {
    let config = features.config.get()?;
    let unaligned =
      UnalignedModes { mode: configured_mode(&config).as_str(), covers: is_reconciled };
    features.store.archive_alignment.set(ArchiveAlignment::Pending(unaligned));
    let after = Arc::clone(&features);
    let run = Box::pin(async move {
      if !after.services.wait_deferred_reads().await {
        return Ok(());
      }
      match reconcile(&after).await {
        Ok(true) => after.store.archive_alignment.set(ArchiveAlignment::Aligned),
        Ok(false) => {}
        Err(error) => {
          after.store.archive_alignment.set(ArchiveAlignment::Failed(unaligned));
          return Err(error);
        }
      }
      Ok(())
    });
    spawn_after_port("thread_archive_policy", run, features);
    Ok(())
  })
}

/// Register the feature's archive-mode config and reconcile step.
pub fn register(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.config_section(section())?;
  registry.pre_recovery_step("thread_archive_policy", Arc::new(reconcile_step))
}
