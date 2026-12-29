//! The web reply package's registrations: the internal router and its path claim, the turn and sidebar contributions,
//! the service that keeps the login asks, and the web-reply status field of each session.

use std::sync::Arc;

use axum::Router;
use axum::routing::post;
use charliebot_compat::routing::{get_only, post_only, refuse_other_methods};
use charliebot_core::event_types;
use charliebot_core::metadata_slot::{MetadataFile, MetadataSlot, SlotField};
use charliebot_services::{FeatureContext, HookError, RuntimeHooks};
use serde_json::Value;

use crate::login_marks::LoginMarks;
use crate::route_paths::{
  COLD_READ_CHECK_PATH, DIALOG_PATH, DRAFT_UNREAD_PATH, PATHS, REPLY_PATH, REPLY_UNREAD_PATH,
  STATUS_CONFIRM_PATH, STATUS_PATH, STATUS_UNREAD_PATH, TASK_CONDITIONS_ROUND_PATH,
};
use crate::sidebar::WebReplySidebar;
use crate::turn_contribution::WebReplyTurnContribution;
use crate::{api, config, status_record};

/// `register`: the `/api/internal` router, then the turn and sidebar contributions, then the
/// web-reply status field of each session.
pub fn register(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.register_idle_due(crate::pending_wake::idle_due)?;
  registry.router(routes, matches)?;
  registry.turn_contribution(event_types::WEB_REPLY, Arc::new(WebReplyTurnContribution))?;
  registry.sidebar_contribution(event_types::WEB_REPLY, Arc::new(WebReplySidebar))?;
  registry.service(Arc::new(LoginMarks::default()))?;
  registry.config_section(config::section())?;
  registry.status_holds(status_record::status_holds)?;
  registry.session_news(crate::session_news::reader())?;
  registry.register_page_answer_close(crate::status::page_answer::close())?;
  registry.metadata_slot_with_validator(
    MetadataSlot {
      owner: event_types::WEB_REPLY,
      on: MetadataFile::Session,
      after: None,
      fields: vec![
        SlotField { name: event_types::WEB_STATUS, default: Value::Null },
        SlotField { name: event_types::STATUS_CHECKS, default: Value::Bool(true) },
      ],
    },
    status_record::validate_session_fields,
  )
}

/// The web reply routes, with the feature context as their state. The reply and dialog paths have one method each; the
/// status path answers POST and GET, and the 405 body names the first route of the path, which is the POST route.
pub(crate) fn routes(features: &Arc<FeatureContext>) -> Router {
  Router::new()
    .route(REPLY_PATH, post_only(api::post_reply))
    .route(REPLY_UNREAD_PATH, post_only(api::post_reply_unread))
    .route(COLD_READ_CHECK_PATH, post_only(api::post_cold_read_check))
    .route(DIALOG_PATH, get_only(api::get_dialog))
    .route(STATUS_PATH, refuse_other_methods(post(api::post_status).get(api::get_status), "POST"))
    .route(STATUS_CONFIRM_PATH, post_only(api::post_status_confirm))
    .route(STATUS_UNREAD_PATH, post_only(api::post_status_unread))
    .route(DRAFT_UNREAD_PATH, post_only(api::post_draft_unread))
    .route(TASK_CONDITIONS_ROUND_PATH, post_only(api::post_task_conditions_round))
    .with_state(Arc::clone(features))
}

/// Whether a path is one of the web reply routes, whatever the method. The server's trailing-slash redirect asks this
/// of the slash-toggled path.
fn matches(path: &str) -> bool {
  PATHS.contains(&path)
}
