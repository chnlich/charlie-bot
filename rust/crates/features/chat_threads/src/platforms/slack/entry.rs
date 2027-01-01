//! The Slack package's registrations: the service and its routes, the draft platform, the config section, the thread
//! fields of a session, the turn contribution, the scheduled handler of training job alerts, and the DMs to a user and
//! to the host owner.

use std::sync::Arc;

use anyhow::Context;
use charliebot_core::metadata_slot::{
  MetadataFile, MetadataSlot, SlotField, ThreadSlot, validate_thread_slot,
};
use charliebot_services::Late;
use charliebot_services::hooks::OwnerDmFn;
use charliebot_services::{FeatureContext, HookError, RuntimeHooks};
use charliebot_session_api::Handles;
use charliebot_store::metadata::SUCCESSOR_SESSION_ID;
use futures_util::future::BoxFuture;
use serde_json::Value;

use crate::channel_service::ChannelService;
use crate::listener::hook::ChannelListenerHook;
use crate::platforms::slack::config::{self, SlackConfig};
use crate::platforms::slack::driver::SlackDriver;
use crate::platforms::slack::slack_client::SlackClient;
use crate::platforms::slack::{api, draft, metadata};
use crate::turn_contribution::ChannelTurn;

/// The thread fields of a Slack session's metadata slot.
const THREAD_SLOT: ThreadSlot = ThreadSlot {
  origin_field: metadata::SLACK_ORIGIN,
  origin_type: "SlackOrigin",
  origin_keys: &["team_id", "channel_id", metadata::STORED_THREAD_TS],
};

/// `register`: the service, the routes and the package's other registrations, in server order.
pub fn register(registry: &mut RuntimeHooks, handles: &Late<Handles>) -> Result<(), HookError> {
  register_with_owner_dm(registry, handles, post_owner_dm)
}

pub(crate) fn register_with_owner_dm(
  registry: &mut RuntimeHooks,
  handles: &Late<Handles>,
  owner_dm: OwnerDmFn,
) -> Result<(), HookError> {
  registry.service(Arc::new(ChannelService::<SlackDriver>::new(handles.clone())))?;
  let api_handles = handles.clone();
  registry.router(move |_| api::routes(&api_handles.get()), api::matches)?;
  registry.draft_platform(config::NAME, draft::platform_factory())?;
  registry.config_section(config::section())?;
  registry.metadata_slot_with_validator(
    MetadataSlot {
      owner: config::NAME,
      on: MetadataFile::Session,
      after: Some(SUCCESSOR_SESSION_ID),
      fields: [THREAD_SLOT.origin_field]
        .into_iter()
        .map(|name| SlotField { name, default: Value::Null })
        .collect(),
    },
    |values| validate_thread_slot(values, &THREAD_SLOT),
  )?;
  registry.thread_origin_field(config::NAME, THREAD_SLOT.origin_field)?;
  registry.listener_platform(
    config::NAME,
    Arc::new(ChannelListenerHook::<SlackDriver>::new(handles.clone())),
  )?;
  registry
    .turn_contribution(config::NAME, Arc::new(ChannelTurn::<SlackDriver>::new(handles.clone())))?;
  crate::platforms::slack::job_notices::register(registry, handles)?;
  registry.user_dm(post_user_dm)?;
  registry.owner_dm(owner_dm)
}

fn post_user_dm<'a>(
  features: &'a FeatureContext,
  user: &'a str,
  text: &'a str,
) -> BoxFuture<'a, anyhow::Result<String>> {
  Box::pin(async move {
    let client = SlackClient::from_features(features)?;
    client.post_dm(user, text).await
  })
}

/// The host owner is the first id in `slack.allowed_user_ids`. A host that serves several people lists only the owner
/// there.
fn post_owner_dm<'a>(
  features: &'a FeatureContext,
  text: &'a str,
) -> BoxFuture<'a, anyhow::Result<String>> {
  Box::pin(async move {
    let cfg = features.config.get()?;
    let owner = cfg
      .section::<SlackConfig>(config::NAME)
      .allowed_user_ids
      .first()
      .cloned()
      .context("the slack section names no allowed user to DM")?;
    let client = SlackClient::from_features(features)?;
    client.post_dm(&owner, text).await
  })
}
