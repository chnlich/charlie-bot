//! The Slack driver: the facts, gates and listener entry points of the Slack platform that the shared engine reads.

use std::sync::Arc;

use charliebot_session_api::Handles;

use charliebot_core::config::CharlieBotConfig;
use charliebot_core::credentials::{BOT_TOKEN_FIELD, CredentialValue, Credentials};
use charliebot_services::listener::ResolvedPlace;
use charliebot_services::{FeatureContext, service_names};
use charliebot_store::metadata::SessionMetadata;
use futures_util::future::BoxFuture;
#[cfg(test)]
use serde_json::Value;

use crate::driver::ChannelDriver;
#[cfg(test)]
use crate::driver::OriginFixture;
use crate::listener::arrival::listened_origin;
use crate::listener::session_place::whole_channel_id;
use crate::platforms::slack::config::{NAME, SlackConfig};
use crate::platforms::slack::listener_platform;
use crate::platforms::slack::metadata::{SlackOrigin, slack_origin};
use crate::platforms::slack::slack_listener;
use crate::platforms::slack::thread_adapter::SlackThreadAdapter;
use crate::platforms::slack::thread_contract::{
  SLACK, channel_contract_part, operator_mention, thread_contract_part,
};
use crate::thread_base::{ThreadAdapter, ThreadPlatform};

/// The Slack driver, the one value the shared engine is parameterized over for Slack.
pub struct SlackDriver;

impl ChannelDriver for SlackDriver {
  const NAME: &'static str = SLACK.name;
  const SERVICE_NAME: &'static str = service_names::SLACK;

  fn platform() -> &'static ThreadPlatform {
    &SLACK
  }

  fn configured(features: &FeatureContext) -> anyhow::Result<bool> {
    let config = features.config.get()?;
    let credentials = features.credentials.get()?;
    Ok(configured_settings(config.section::<SlackConfig>(NAME), &credentials))
  }

  fn run_listener(handles: Arc<Handles>) -> BoxFuture<'static, anyhow::Result<()>> {
    Box::pin(slack_listener::run_listener(handles))
  }

  fn backfill_lost_summons(handles: Arc<Handles>) -> BoxFuture<'static, anyhow::Result<usize>> {
    Box::pin(async move {
      slack_listener::backfill_lost_summons(&handles).await.map_err(anyhow::Error::from)
    })
  }

  fn contract_part(
    meta: &SessionMetadata,
    cfg: &CharlieBotConfig,
  ) -> anyhow::Result<Option<String>> {
    let mention = operator_mention(cfg);
    if let Some(origin) = answered_thread(meta, cfg)? {
      return Ok(Some(thread_contract_part(&origin, mention.as_deref())));
    }
    Ok(
      whole_channel_id(&cfg.charliebot_home, &SLACK, &meta.id)?
        .map(|channel_id| channel_contract_part(&channel_id, mention.as_deref())),
    )
  }

  fn adapter(handles: &Arc<Handles>) -> Arc<dyn ThreadAdapter> {
    let _features = &handles.features;
    Arc::new(SlackThreadAdapter::lazy(Arc::clone(&handles.features)))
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
      crate::platforms::slack::listener_intake::catch_up_session(&handles, session_id, request_id)
        .await
    })
  }

  fn is_operator(features: &FeatureContext, sender: &str) -> anyhow::Result<bool> {
    listener_platform::is_operator(features, sender)
  }

  /// A Slack direct-message channel id starts with `D`; the listener key's second field is the channel id.
  fn operator_dm_key(key: &str) -> bool {
    crate::listener::place::split_key(key, 3).is_some_and(|parts| parts[1].starts_with('D'))
  }
}

/// The Slack thread the session answers in: its origin, or the thread its listener file names when it was attached.
fn answered_thread(
  meta: &SessionMetadata,
  cfg: &CharlieBotConfig,
) -> anyhow::Result<Option<SlackOrigin>> {
  if let Some(origin) = slack_origin(meta)? {
    return Ok(Some(origin));
  }
  listened_origin(&SLACK, &cfg.charliebot_home, &meta.id)?
    .map(serde_json::from_value::<SlackOrigin>)
    .transpose()
    .map_err(Into::into)
}

fn configured_settings(config: &SlackConfig, credentials: &Credentials) -> bool {
  crate::platforms::slack::config::credential_value(credentials, BOT_TOKEN_FIELD)
    .is_some_and(CredentialValue::is_truthy)
    && crate::platforms::slack::config::credential_value(
      credentials,
      crate::platforms::slack::config::APP_TOKEN_FIELD,
    )
    .is_some_and(CredentialValue::is_truthy)
    && !config.allowed_user_ids.is_empty()
}

#[cfg(test)]
impl OriginFixture for SlackDriver {
  fn complete_origin() -> Value {
    serde_json::json!({"team_id": "T1", "channel_id": "C1", "thread_ts": "1700000000.000100"})
  }

  fn origin_missing_a_field() -> Value {
    serde_json::json!({"team_id": "T1", "channel_id": "C1"})
  }
}

#[cfg(test)]
mod tests {
  use charliebot_services::Late;
  use charliebot_services::hooks::{Phase, Service};

  use super::*;
  use crate::channel_service::ChannelService;

  #[test]
  fn the_service_takes_its_name_from_the_driver_and_starts_ready() {
    let service = ChannelService::<SlackDriver>::new(Late::default());
    assert_eq!(Service::name(&service), service_names::SLACK);
    assert_eq!(Service::phase(&service), Phase::Ready);
  }

  #[test]
  fn the_contract_part_names_the_channel_and_the_thread() {
    let origin = SlackOrigin {
      team_id: "T1".into(),
      channel_id: "C1".into(),
      thread_ts: "1700000000.000100".into(),
    };
    let part = thread_contract_part(&origin, Some("<@U0SYNTHETIC>"));
    assert!(part.contains("C1") && part.contains("1700000000.000100"), "{part}");
    assert!(part.contains("操作者的提及形式是 `<@U0SYNTHETIC>`"), "{part}");
    assert!(!thread_contract_part(&origin, None).contains("提及形式"));
  }

  #[test]
  fn the_operator_dm_key_is_a_thread_key_whose_channel_id_starts_with_d() {
    assert!(SlackDriver::operator_dm_key("T_TEST-D_TEST-1700000000.000001"));
    assert!(!SlackDriver::operator_dm_key("T_TEST-C_TEST-1700000000.000001"));
    assert!(!SlackDriver::operator_dm_key("T_TEST-C_TEST"), "a channel key names no thread");
    assert!(!SlackDriver::operator_dm_key("place-1"), "a key without the Slack shape is no place");
  }
}

#[cfg(test)]
mod gate_tests {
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
  fn the_entrypoint_requires_both_tokens_and_at_least_one_allowed_user() {
    let (_dir, complete_credentials) = credentials("slack:\n  bot_token: bot\n  app_token: app\n");
    assert!(!configured_settings(&SlackConfig::default(), &complete_credentials));
    assert!(!configured_settings(
      &SlackConfig { allowed_user_ids: vec!["U0SYNTHETIC".to_string()], ..SlackConfig::default() },
      &credentials("slack:\n  bot_token: bot\n").1,
    ));
    assert!(configured_settings(
      &SlackConfig { allowed_user_ids: vec!["U0SYNTHETIC".to_string()], ..SlackConfig::default() },
      &complete_credentials,
    ));
  }
}
