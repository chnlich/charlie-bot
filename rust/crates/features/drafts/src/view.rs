//! What a card shows of one registered draft: the registered text, its target and its state, all from the session log,
//! with the platform's names resolved at this read. Nothing here is stored.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use charliebot_compat::responses;
use charliebot_services::FeatureContext;
use charliebot_services::draft::{DraftDisplay, DraftPart};
use charliebot_store::draft_origin::DraftLogs;
use serde::Serialize;
use serde_json::json;

use crate::error::{DraftError, error_response};
use crate::log::{self, DraftState};
use crate::send::platform;

/// The answer of the draft read route.
#[derive(Debug, Serialize)]
pub struct DraftView {
  pub platform_name: String,
  pub target: String,
  pub title: Option<String>,
  pub action: Option<String>,
  pub target_url: Option<String>,
  /// The registered body: the bytes that a send posts.
  pub body: String,
  /// The body as the platform will show it.
  pub parts: Vec<DraftPart>,
  /// The name of the operator the message goes out as.
  pub author: Option<String>,
  #[serde(flatten)]
  pub state: DraftState,
}

pub(crate) async fn route(
  State(features): State<Arc<FeatureContext>>,
  Path((session_id, draft_id)): Path<(String, String)>,
) -> Response {
  match read(&features, &session_id, &draft_id).await {
    Ok(view) => responses::json(StatusCode::OK, &json!(view)),
    Err(error) => error_response(error),
  }
}

/// The view of `draft_id` in `session_id`.
async fn read(
  features: &FeatureContext,
  session_id: &str,
  draft_id: &str,
) -> Result<DraftView, DraftError> {
  let internal = |error: String| DraftError::Internal(error);
  match features.store.get_session(session_id).await {
    Ok(Some(_)) => {}
    Ok(None) => return Err(DraftError::SessionMissing),
    Err(error) => return Err(internal(error.to_string())),
  }
  let (_, events) = features
    .store
    .draft_log(&mut DraftLogs::new(), session_id, draft_id)
    .map_err(|error| internal(error.to_string()))?;
  let Some((draft, state)) = log::state(events.iter(), draft_id) else {
    return Err(DraftError::NotRegistered(format!(
      "draft {draft_id} is not registered in session {session_id}"
    )));
  };
  // A platform that cannot be built (a missing credential) still shows the draft, with its raw target.
  let display = match platform(features, &draft.platform) {
    Ok(platform) => platform.display(&draft.target, &draft.body).await,
    Err(error) => {
      tracing::warn!(session_id, draft_id, ?error, "draft_display_without_platform");
      DraftDisplay {
        platform_name: draft.platform.clone(),
        target: draft.target.to_string(),
        title: None,
        action: None,
        target_url: None,
        parts: vec![DraftPart::text(draft.body.clone())],
      }
    }
  };
  let config = features.config.get().map_err(|error| internal(error.to_string()))?;
  let author = match &state {
    DraftState::Sent { sender, .. } if display.action.is_some() => Some(sender.clone()),
    _ => config.ui.user_name.clone(),
  };
  Ok(DraftView {
    platform_name: display.platform_name,
    target: display.target,
    title: display.title,
    action: display.action,
    target_url: display.target_url,
    body: draft.body,
    parts: display.parts,
    author,
    state,
  })
}
