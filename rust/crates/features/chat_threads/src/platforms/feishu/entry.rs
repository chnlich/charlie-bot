//! The Feishu package's registrations: the service, the routes, the config section, the thread fields of a session and
//! the turn contribution.

use std::sync::Arc;

use charliebot_services::Late;
use charliebot_session_api::Handles;

use charliebot_core::metadata_slot::{MetadataFile, MetadataSlot, SlotField, valid_origin};
use charliebot_services::{HookError, RuntimeHooks};
use charliebot_store::metadata::SUCCESSOR_SESSION_ID;
use serde_json::{Map, Value};

use crate::channel_service::ChannelService;
use crate::listener::hook::ChannelListenerHook;
use crate::platforms::feishu::driver::FeishuDriver;
use crate::platforms::feishu::package::NAME;
use crate::platforms::feishu::{api, config, metadata};
use crate::turn_contribution::ChannelTurn;

/// The service, the routes and the package's other registrations, all registered in server order.
pub fn register(registry: &mut RuntimeHooks, handles: &Late<Handles>) -> Result<(), HookError> {
  registry.service(Arc::new(ChannelService::<FeishuDriver>::new(handles.clone())))?;
  let api_handles = handles.clone();
  registry.router(move |_| api::routes(&api_handles.get()), api::matches)?;
  registry.config_section(config::section())?;
  registry.metadata_slot_with_validator(
    MetadataSlot {
      owner: NAME,
      on: MetadataFile::Session,
      after: Some(SUCCESSOR_SESSION_ID),
      fields: [metadata::FEISHU_ORIGIN]
        .into_iter()
        .map(|name| SlotField { name, default: Value::Null })
        .collect(),
    },
    validate_session_fields,
  )?;
  registry.thread_origin_field(NAME, metadata::FEISHU_ORIGIN)?;
  registry
    .listener_platform(NAME, Arc::new(ChannelListenerHook::<FeishuDriver>::new(handles.clone())))?;
  registry.turn_contribution(NAME, Arc::new(ChannelTurn::<FeishuDriver>::new(handles.clone())))
}

fn validate_session_fields(values: &mut Map<String, Value>) -> Option<String> {
  if let Some(origin) = values.get_mut(metadata::FEISHU_ORIGIN)
    && !valid_origin(origin, &metadata::ORIGIN_REQUIRED_FIELDS, &metadata::ORIGIN_OPTIONAL_FIELDS)
  {
    return Some("feishu_origin must be a FeishuOrigin or null".to_string());
  }
  None
}
