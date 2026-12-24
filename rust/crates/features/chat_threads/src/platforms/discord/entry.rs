//! The Discord package's registrations: the service, the routes, the config section, the thread fields of a session and
//! the turn contribution.

use std::sync::Arc;

use charliebot_services::Late;
use charliebot_session_api::Handles;

use charliebot_core::metadata_slot::{
  MetadataFile, MetadataSlot, SlotField, ThreadSlot, validate_thread_slot,
};
use charliebot_services::{HookError, RuntimeHooks};
use charliebot_store::metadata::SUCCESSOR_SESSION_ID;
use serde_json::Value;

use crate::channel_service::ChannelService;
use crate::listener::hook::ChannelListenerHook;
use crate::platforms::discord::driver::DiscordDriver;
use crate::platforms::discord::origin_keys::{GUILD_ID, PARENT_CHANNEL_ID, THREAD_ID};
use crate::platforms::discord::{api, config, metadata};
use crate::turn_contribution::ChannelTurn;

/// The thread fields of a Discord session's metadata slot.
const THREAD_SLOT: ThreadSlot = ThreadSlot {
  origin_field: metadata::DISCORD_ORIGIN,
  origin_type: "DiscordOrigin",
  origin_keys: &[GUILD_ID, PARENT_CHANNEL_ID, THREAD_ID],
};

/// `register`: the service, the routes and the package's other registrations, in server order.
pub fn register(registry: &mut RuntimeHooks, handles: &Late<Handles>) -> Result<(), HookError> {
  registry.service(Arc::new(ChannelService::<DiscordDriver>::new(handles.clone())))?;
  let api_handles = handles.clone();
  registry.router(move |_| api::routes(&api_handles.get()), api::matches)?;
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
    Arc::new(ChannelListenerHook::<DiscordDriver>::new(handles.clone())),
  )?;
  registry
    .turn_contribution(config::NAME, Arc::new(ChannelTurn::<DiscordDriver>::new(handles.clone())))
}
