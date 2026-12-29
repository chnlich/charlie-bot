//! The one registration path of a draft: validation, then one `draft_registered` event in the session log.
//!
//! The register route and the program's automatic drafts both run through [`register_draft`], so a draft from either
//! origin passes the same cold-read check and the same target validation.

use charliebot_core::event_types::{self, AI_AUTO_REPLY_PREFIX};
use charliebot_core::reply_to;
use charliebot_core::text_repr::sha256_hex;
use charliebot_services::FeatureContext;
use charliebot_services::draft::NewDraft;
use charliebot_store::control_events::ACTOR_FIELD;
use charliebot_store::draft_origin::DraftLogs;
use charliebot_store::metadata::UtcDateTime;
use charliebot_tasks::cold_read_advice;
use serde_json::json;
use uuid::Uuid;

use crate::asked;
use crate::error::DraftError;
use crate::log;
use crate::send::platform;
use crate::withdraw::withdraw_draft;

/// Validates the draft and appends its `draft_registered` event. Returns the new draft id.
pub async fn register_draft(
  features: &FeatureContext,
  draft: NewDraft,
) -> Result<String, DraftError> {
  let findings = features
    .unglossed_findings(&[draft.body.as_str()])
    .map_err(|error| DraftError::Internal(error.to_string()))?;
  if let Some(reason) = cold_read_advice::refusal_of(&findings) {
    return Err(DraftError::Invalid(reason));
  }
  let reply_to = reply_to::event_value(draft.reply_to).map_err(DraftError::Invalid)?;
  match features.store.get_session(&draft.session_id).await {
    Ok(Some(_)) => {}
    Ok(None) => return Err(DraftError::SessionMissing),
    Err(error) => return Err(DraftError::Internal(error.to_string())),
  }
  let mut copied_from = None;
  if let Some(replaces) = draft.replaces.as_deref() {
    // A card loses its button only when `replaces` is the full id of a draft that this session carries.
    let (holder, events) = features
      .store
      .draft_log(&mut DraftLogs::new(), &draft.session_id, replaces)
      .map_err(|error| DraftError::Internal(error.to_string()))?;
    if log::state(events.iter(), replaces).is_none() {
      return Err(DraftError::Invalid(format!(
        "replaces {replaces} names no draft registered in this session; give the full draft id of a draft of this \
         session"
      )));
    }
    copied_from = (holder != draft.session_id).then_some(holder);
  }
  let platform = platform(features, &draft.platform)?;
  let target = platform.validate_target(&draft.target).map_err(DraftError::Invalid)?;
  platform.check_body(&target, &draft.body).map_err(DraftError::Invalid)?;
  let target_label = platform.target_label(&target);
  let sha256 = sha256_hex(&draft.body);
  if let Some(asked_by) = draft.asked_by {
    if platform.operator_only(&target) {
      return Err(DraftError::Invalid(format!(
        "asked_by lets an agent send a draft, and only the operator's click sends a {target_label}"
      )));
    }
    if !draft.body.starts_with(AI_AUTO_REPLY_PREFIX) {
      return Err(DraftError::Invalid(format!(
        "asked_by applies only to a body that starts with {AI_AUTO_REPLY_PREFIX}"
      )));
    }
    asked::operator_message(features, &draft.session_id, asked_by)?;
  }
  let created_at = UtcDateTime::now().to_isoformat_text();
  let draft_id = Uuid::new_v4().to_string();
  // The old card of a copied draft ends where it was registered too, before the new card can be sent.
  if let (Some(holder), Some(replaces)) = (copied_from, draft.replaces.as_deref()) {
    match withdraw_draft(features, &holder, replaces, draft.actor).await {
      Ok(()) | Err(DraftError::AlreadySent(_) | DraftError::Replaced(_)) => {}
      Err(error) => return Err(error),
    }
  }
  let event = json!({
    "type": event_types::DRAFT_REGISTERED,
    "id": draft_id.clone(),
    ACTOR_FIELD: draft.actor,
    log::DRAFT_ID: draft_id.clone(),
    log::PLATFORM: draft.platform,
    log::TARGET: target,
    log::TARGET_LABEL: target_label,
    log::BODY: draft.body,
    log::REPLACES: draft.replaces,
    log::REPLY_TO: reply_to,
    log::SHA256: sha256,
    log::ASKED_BY: draft.asked_by,
    log::CREATED_AT: created_at,
  });
  features
    .store
    .persist_and_broadcast(&draft.session_id, event)
    .await
    .map_err(|error| DraftError::Internal(error.to_string()))?;
  Ok(draft_id)
}
