//! The asked-by route: the operator's words that a draft's cold read judges, refused to any other session.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::State;
use axum::http::{Request, StatusCode};
use axum::response::Response;
use charliebot_compat::extract::{self, ValidatedJson};
use charliebot_compat::responses;
use charliebot_services::FeatureContext;
use charliebot_services::caller;
use charliebot_services::caller_identity::CallerIdentity;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::asked;
use crate::error::{DraftError, error_response};
use crate::send::platform;

/// The body of the asked-by route. `platform` and `target` name where the draft would go.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AskedBody {
  session_id: String,
  platform: String,
  target: Map<String, Value>,
  asked_by: u64,
  /// The id of the card that the new draft replaces.
  replaces: Option<String>,
}

/// Answers the words of the event a draft names, the messages around it and what the operator was looking at, for the
/// draft's cold read, with the draft's place unless the draft is the operator's own decision. An event that is not the
/// operator's own message in the calling session is refused.
pub async fn route(
  State(features): State<Arc<FeatureContext>>,
  request: Request<Body>,
) -> Response {
  let (parts, stream) = request.into_parts();
  let json = match extract::read_json(&parts.headers, stream).await {
    Ok(json) => json,
    Err(response) => return *response,
  };
  let caller = match caller::resolve_caller(&parts.headers, &features) {
    Ok(caller) => caller,
    Err(response) => return response,
  };
  let ValidatedJson(model) = match ValidatedJson::<AskedBody>::from_json(json) {
    Ok(model) => model,
    Err(response) => return *response,
  };
  if let Some(refusal) = other_session(&caller, &model.session_id) {
    return error_response(refusal);
  }
  let platform = match platform(&features, &model.platform) {
    Ok(platform) => platform,
    Err(error) => return error_response(error),
  };
  let target = match platform.validate_target(&Value::Object(model.target)) {
    Ok(target) => target,
    Err(error) => return error_response(DraftError::Invalid(error)),
  };
  let replaces = model.replaces.as_deref();
  let conversation =
    match asked::conversation(&features, &model.session_id, model.asked_by, replaces, None).await {
      Ok(conversation) => conversation,
      Err(error) => return error_response(error),
    };
  // The label of an operator's decision names the decision, and a reader that sees it tends to agree with it.
  if platform.operator_only(&target) {
    return responses::json(StatusCode::OK, &json!({"messages": conversation}));
  }
  let name = platform.display(&target, "").await.target;
  let place = format!("{name} ({})", platform.target_label(&target));
  responses::json(StatusCode::OK, &json!({"place": place, "messages": conversation}))
}

/// The refusal of a session that names another session's message.
pub fn other_session(caller: &CallerIdentity, session_id: &str) -> Option<DraftError> {
  caller.session_id().filter(|calling| *calling != session_id).map(|calling| {
    DraftError::NotPermitted(format!(
      "session {calling} may not rest a draft on a message of session {session_id}"
    ))
  })
}
