//! The chat-thread archive-mode config, the policy values a binding writes, and the server-start reconcile.

use std::sync::Arc;

use charliebot_core::config::CharlieBotConfig;
use charliebot_core::utc_datetime::UtcDateTime;
use charliebot_registry::thread_origin::platform_of;
use charliebot_registry::{FeatureContext, Registry, RegistryError};
use charliebot_store::metadata::SessionStatus;
use charliebot_store::{StoreError, StoreResult};
use charliebot_tasks::session_archive;
use futures_util::future::BoxFuture;
use serde_json::{Map, Value};

use crate::config::{configured_mode, section};

/// The creation values of the session archive slot for one newly bound thread.
pub fn create_values(config: &CharlieBotConfig, observed_at: UtcDateTime) -> StoreResult<Map<String, Value>> {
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

fn config_error(error: charliebot_core::config::ConfigError) -> StoreError {
  StoreError::new(error.to_string())
}

/// Write the configured archive policy onto one existing thread session under the archive commit lock. This binding
/// observation becomes its latest inbound time.
pub async fn write_binding_policy(
  features: &FeatureContext,
  session_id: &str,
) -> StoreResult<Option<charliebot_store::metadata::SessionMetadata>> {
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
  features.store.invalidate_tree_index();
  let meta = features
    .store
    .load_meta(session_id)
    .await?
    .ok_or_else(|| StoreError::not_found(format!("session {session_id} not found")))?;
  if meta.status == SessionStatus::Archived || features.store.archived_of(session_id)? {
    return Ok(false);
  }
  session_archive::write_inbound_locked(&features.store, &guard, session_id, UtcDateTime::now()).await?;
  Ok(true)
}

/// Reconcile every stored thread session, active and archived, to the configured archive mode.
///
/// A session that first becomes `ttl` without an inbound time starts its clock at this reconcile. The step is
/// permanent rather than a one-time migration: a config edit followed by a restart aligns the stored sessions again.
pub async fn reconcile(features: &FeatureContext) -> anyhow::Result<()> {
  let config = features.config.get()?;
  let mode = configured_mode(&config);
  let mut aligned = 0usize;
  for status in [SessionStatus::Active, SessionStatus::Archived] {
    for meta in features.store.list_sessions_readonly(status)? {
      if platform_of(&meta).is_none() {
        continue;
      }
      session_archive::write_fields(&features.store, &meta.id, mode.as_str(), None).await?;
      aligned += 1;
    }
  }
  tracing::info!(archive_mode = mode.as_str(), sessions = aligned, "thread_archive_policy_reconciled");
  Ok(())
}

/// The registered server-start reconcile step.
pub fn reconcile_step(features: Arc<FeatureContext>) -> BoxFuture<'static, anyhow::Result<()>> {
  Box::pin(async move { reconcile(&features).await })
}

/// Register the feature's archive-mode config and reconcile step.
pub fn register(registry: &mut Registry) -> Result<(), RegistryError> {
  registry.config_section(section())?;
  registry.pre_recovery_step("thread_archive_policy", reconcile_step)
}
