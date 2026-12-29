//! The Feishu driver: the facts, gates and listener entry points of the Feishu platform that the shared engine reads.

use std::sync::Arc;

use charliebot_session_api::Handles;
#[cfg(test)]
use serde_json::Value;

use charliebot_core::config::CharlieBotConfig;
use charliebot_core::credentials::Credentials;
use charliebot_services::listener::ResolvedPlace;
use charliebot_services::{FeatureContext, service_names};
use charliebot_store::metadata::SessionMetadata;
use futures_util::future::BoxFuture;

use crate::driver::ChannelDriver;
#[cfg(test)]
use crate::driver::OriginFixture;
use crate::listener::place::split_key;
use crate::platforms::feishu::adapter::{Bot, backfill_lost_summons};
use crate::platforms::feishu::api_base::api_base_of;
use crate::platforms::feishu::config::FeishuConfig;
use crate::platforms::feishu::listener::run_listener;
use crate::platforms::feishu::listener_intake;
use crate::platforms::feishu::listener_platform;
use crate::platforms::feishu::metadata::feishu_origin;
use crate::platforms::feishu::operator_dm;
use crate::platforms::feishu::owners;
use crate::platforms::feishu::package::NAME;
use crate::platforms::feishu::thread_contract::{
  FEISHU, channel_contract_part, operator_mention, several_contract_part, thread_contract_part,
};
use crate::thread_base::{ThreadAdapter, ThreadPlatform};
use crate::thread_contract::{Listening, listening};

/// The Feishu driver, the one value the shared engine is parameterized over for Feishu.
pub struct FeishuDriver;

impl ChannelDriver for FeishuDriver {
  const NAME: &'static str = FEISHU.name;
  const SERVICE_NAME: &'static str = service_names::FEISHU;
  const LISTENER_CREDENTIALS: &'static [&'static str] = LISTENER_CREDENTIALS;

  fn platform() -> &'static ThreadPlatform {
    &FEISHU
  }

  fn configured(features: &FeatureContext) -> anyhow::Result<bool> {
    let config = features.config.get()?;
    let credentials = features.credentials.get()?;
    Ok(configured_settings(config.section::<FeishuConfig>(NAME), &credentials))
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
    let stored = feishu_origin(meta)?.and_then(|_| meta.extra(FEISHU.origin_field).cloned());
    Ok(match listening(&FEISHU, stored, &cfg.charliebot_home, &meta.id)? {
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
    Box::pin(
      async move { listener_intake::catch_up_session(&handles, session_id, request_id).await },
    )
  }

  fn is_operator(features: &FeatureContext, sender: &str) -> anyhow::Result<bool> {
    owners::is_operator(features, sender)
  }

  /// A direct-message place's chat id carries the `.dm` suffix; the listener key's second field is the chat id.
  fn operator_dm_key(key: &str) -> bool {
    split_key(key, 3).is_some_and(|parts| operator_dm::is_dm_chat_id(parts[1]))
  }
}

const LISTENER_CREDENTIALS: &[&str] = &["app_id", "app_secret"];

fn configured_settings(config: &FeishuConfig, credentials: &Credentials) -> bool {
  LISTENER_CREDENTIALS.iter().all(|key| credentials.is_configured(NAME, key))
    && !config.allowed_users.is_empty()
}

#[cfg(test)]
impl OriginFixture for FeishuDriver {
  fn complete_origin() -> Value {
    serde_json::json!({"tenant_key": "synthetic-tenant", "chat_id": "oc_synthetic", "root_id": "om_synthetic_root"})
  }

  fn origin_missing_a_field() -> Value {
    serde_json::json!({"tenant_key": "synthetic-tenant", "chat_id": "oc_synthetic"})
  }
}

#[cfg(test)]
mod gate_tests {
  use charliebot_core::credentials::load_credentials;
  use indexmap::IndexMap;
  use tempfile::TempDir;

  use super::*;

  fn credentials(text: &str) -> (TempDir, Credentials) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("credentials.yaml"), text).unwrap();
    let credentials = load_credentials(dir.path()).unwrap();
    (dir, credentials)
  }

  #[test]
  fn the_entrypoint_requires_the_app_credentials_and_an_owner() {
    let (_dir, app) =
      credentials("feishu:\n  app_id: cli_synthetic\n  app_secret: synthetic-secret\n");
    let (_dir, no_secret) = credentials("feishu:\n  app_id: cli_synthetic\n  app_secret: \"\"\n");
    let allowed = FeishuConfig {
      allowed_users: IndexMap::from([(
        "ou_0000000000000000000000000000000000000001".to_string(),
        "tester".to_string(),
      )]),
    };
    assert!(!configured_settings(&FeishuConfig::default(), &app));
    assert!(!configured_settings(&allowed, &no_secret));
    assert!(configured_settings(&allowed, &app));
  }
}
