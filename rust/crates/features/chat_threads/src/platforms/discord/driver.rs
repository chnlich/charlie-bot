//! The Discord driver: the facts, gates and listener entry points of the Discord platform that the shared engine reads.

use std::sync::Arc;

use charliebot_session_api::Handles;
#[cfg(test)]
use serde_json::Value;

use charliebot_core::config::CharlieBotConfig;
use charliebot_core::credentials::{CredentialValue, Credentials};
use charliebot_services::listener::ResolvedPlace;
use charliebot_services::{FeatureContext, service_names};
use charliebot_store::metadata::SessionMetadata;
use futures_util::future::BoxFuture;

use crate::driver::ChannelDriver;
#[cfg(test)]
use crate::driver::OriginFixture;
use crate::listener::place::split_key;
use crate::platforms::discord::api_base::api_base_of;
use crate::platforms::discord::config::{DiscordConfig, NAME};
use crate::platforms::discord::discord_listener::{
  Bot, backfill_lost_summons, client_of, listener_adapter, run_listener,
};
use crate::platforms::discord::listener_intake;
use crate::platforms::discord::listener_platform;
use crate::platforms::discord::metadata::discord_origin;
use crate::platforms::discord::operator_dm::DM_GUILD;
use crate::platforms::discord::thread_contract::{
  DISCORD, channel_contract_part, operator_mention, several_contract_part, thread_contract_part,
};
use crate::thread_base::{ThreadAdapter, ThreadPlatform};
use crate::thread_contract::{Listening, listening};

/// The Discord driver, the one value the shared engine is parameterized over for Discord.
pub struct DiscordDriver;

impl ChannelDriver for DiscordDriver {
  const NAME: &'static str = DISCORD.name;
  const SERVICE_NAME: &'static str = service_names::DISCORD;

  fn platform() -> &'static ThreadPlatform {
    &DISCORD
  }

  fn configured(features: &FeatureContext) -> anyhow::Result<bool> {
    let config = features.config.get()?;
    let credentials = features.credentials.get()?;
    Ok(configured_settings(config.section::<DiscordConfig>(NAME), &credentials))
  }

  fn run_listener(handles: Arc<Handles>) -> BoxFuture<'static, anyhow::Result<()>> {
    Box::pin(run_listener(handles))
  }

  fn backfill_lost_summons(handles: Arc<Handles>) -> BoxFuture<'static, anyhow::Result<usize>> {
    Box::pin(async move { backfill_lost_summons(&handles).await })
  }

  fn contract_part(
    meta: &SessionMetadata,
    cfg: &CharlieBotConfig,
  ) -> anyhow::Result<Option<String>> {
    let mention = operator_mention(cfg);
    let mention = mention.as_deref();
    // The origin parses first, so a stored origin that misses a field fails the build.
    let stored = discord_origin(meta)?.and_then(|_| meta.extra(DISCORD.origin_field).cloned());
    Ok(match listening(&DISCORD, stored, &cfg.charliebot_home, &meta.id)? {
      Listening::Nothing => None,
      Listening::Thread(_) => Some(thread_contract_part(mention)),
      Listening::Channel(id) => Some(channel_contract_part(&id, mention)),
      Listening::Several(places) => Some(several_contract_part(&places, mention)),
    })
  }

  fn adapter(handles: &Arc<Handles>) -> Arc<dyn ThreadAdapter> {
    let _features = &handles.features;
    Bot::new(Arc::clone(handles), api_base_of(&handles.features)).adapter()
  }

  fn resolve_link<'a>(
    features: &'a FeatureContext,
    link: &'a str,
  ) -> BoxFuture<'a, Option<anyhow::Result<ResolvedPlace>>> {
    listener_platform::resolve_link(features, link)
  }

  fn session_reopened<'a>(
    handles: Arc<Handles>,
    session_id: &'a str,
    request_id: &'a str,
  ) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move {
      let features = &handles.features;
      // The place is read before the client: a session that listens to no Discord place needs no bot token.
      let places = listener_intake::session_places(features, session_id)?;
      if places.is_empty() {
        return Ok(());
      }
      let client = client_of(features, &api_base_of(features))?;
      let adapter = listener_adapter(&handles, client.clone());
      listener_intake::catch_up_session(&adapter, &client, &handles, session_id, request_id, places)
        .await
    })
  }

  fn is_operator(features: &FeatureContext, sender: &str) -> anyhow::Result<bool> {
    listener_platform::is_operator(features, sender)
  }

  fn operator_dm_key(key: &str) -> bool {
    split_key(key, 3).is_some_and(|parts| parts[0] == DM_GUILD)
  }
}

fn configured_settings(config: &DiscordConfig, credentials: &Credentials) -> bool {
  crate::platforms::discord::config::bot_token(credentials).is_some_and(CredentialValue::is_truthy)
    && !config.allowed_users.is_empty()
}

#[cfg(test)]
impl OriginFixture for DiscordDriver {
  fn complete_origin() -> Value {
    serde_json::json!({"guild_id": "G1", "parent_channel_id": "C1", "thread_id": "1234567890"})
  }

  fn origin_missing_a_field() -> Value {
    serde_json::json!({"guild_id": "G1", "parent_channel_id": "C1"})
  }
}

#[cfg(test)]
mod gate_tests {
  use indexmap::IndexMap;

  use charliebot_core::credentials::load_credentials;
  use tempfile::TempDir;

  use super::*;

  fn credentials(text: &str) -> (TempDir, Credentials) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("credentials.yaml"), text).unwrap();
    let credentials = load_credentials(dir.path()).unwrap();
    (dir, credentials)
  }

  #[test]
  fn the_entrypoint_requires_a_truthy_token_and_an_allowed_user() {
    let (_dir, token) = credentials("discord:\n  bot_token: synthetic-token\n");
    let (_dir, no_token) = credentials("discord:\n  bot_token: \"\"\n");
    let allowed = DiscordConfig {
      allowed_users: IndexMap::from([("700000000000000001".to_string(), "tester".to_string())]),
    };
    assert!(!configured_settings(&DiscordConfig::default(), &token));
    assert!(!configured_settings(&allowed, &no_token));
    assert!(configured_settings(&allowed, &token));
  }
}
