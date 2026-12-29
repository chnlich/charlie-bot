//! The channel driver: what one chat platform supplies to the shared thread engine. Each platform module implements it
//! on a zero-sized driver type (`SlackDriver`, `FeishuDriver`, `DiscordDriver`). The shared service lifecycle, turn
//! contribution and listener hook are generic over it. The platform's intake, routes and commands stay in its module.

use charliebot_session_api::Handles;
use std::sync::Arc;

use charliebot_core::config::CharlieBotConfig;
use charliebot_services::FeatureContext;
use charliebot_services::listener::ResolvedPlace;
use charliebot_store::metadata::SessionMetadata;
use futures_util::future::BoxFuture;
#[cfg(test)]
use serde_json::Value;

use crate::thread_base::{ThreadAdapter, ThreadPlatform};

/// One chat platform's face to the shared engine.
pub trait ChannelDriver: Send + Sync + 'static {
  /// The platform name the credentials section, the task prefixes and the listener directory spell (the descriptor's
  /// `name`).
  const NAME: &'static str;

  /// The name the entrypoint service registers under, one of `charliebot_services::service_names`.
  const SERVICE_NAME: &'static str;

  /// The platform's facts: its names, its reply and ack event types, its message-id ordering, its listener place
  /// functions and its contract facts.
  fn platform() -> &'static ThreadPlatform;

  /// Whether the platform's stored settings and credentials start its entrypoint service.
  fn configured(features: &FeatureContext) -> anyhow::Result<bool>;

  /// The keys of the channel's `credentials.yaml` section that its listener reads at its start.
  const LISTENER_CREDENTIALS: &'static [&'static str];

  /// The platform's connection loop. It runs until the service cancels its task.
  fn run_listener(handles: Arc<Handles>) -> BoxFuture<'static, anyhow::Result<()>>;

  /// The boot backfill over the summons lost across the restart. It returns how many notices it posted.
  fn backfill_lost_summons(handles: Arc<Handles>) -> BoxFuture<'static, anyhow::Result<usize>>;

  /// The contract part a manager turn of `meta`'s session reads, or None when the session does not answer in this
  /// platform's thread. A stored origin that does not parse fails.
  fn contract_part(
    meta: &SessionMetadata,
    cfg: &CharlieBotConfig,
  ) -> anyhow::Result<Option<String>>;

  /// The platform's thread adapter over the features, built where a hook needs one.
  fn adapter(handles: &Arc<Handles>) -> Arc<dyn ThreadAdapter>;

  /// Resolves a link into the place it names, read from the platform. None when the link is not this platform's.
  fn resolve_link<'a>(
    features: &'a FeatureContext,
    link: &'a str,
  ) -> BoxFuture<'a, Option<anyhow::Result<ResolvedPlace>>>;

  /// Catches the session's listened places of this platform up after the session was reopened from archive.
  /// `request_id` is the request the reopen ran under.
  fn session_reopened<'a>(
    handles: Arc<Handles>,
    session_id: &'a str,
    request_id: &'a str,
  ) -> BoxFuture<'a, anyhow::Result<()>>;

  /// The platform user ids that the config lists as the operator's accounts on this platform.
  fn operator_ids(features: &FeatureContext) -> anyhow::Result<Vec<String>>;

  /// Whether the listener file `key` names the operator's direct-message place, read from the stored key alone: the
  /// pending-wake check asks it without a platform call. A platform whose keys cannot show it answers false.
  fn operator_dm_key(_key: &str) -> bool {
    false
  }
}

/// A platform's synthetic thread origins for the shared tests: a complete origin, and one that misses a field.
#[cfg(test)]
pub(crate) trait OriginFixture: ChannelDriver {
  /// A complete origin in the platform's stored shape.
  fn complete_origin() -> Value;
  /// An origin that misses one of the platform's origin fields.
  fn origin_missing_a_field() -> Value;
}
