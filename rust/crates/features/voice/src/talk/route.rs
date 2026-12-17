//! `POST /api/voice/talk`: opens one live voice session for the talk page. The body holds the two optional strings the
//! session is given: `text`, the reply it reads first (the page puts the session's name first), and `context`, the recent
//! talk. The answer holds the session's id, its token and its socket URL. An unconfigured block answers 400 with the key
//! named, as the other voice routes do.

use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use charliebot_compat::extract::ValidatedJson;
use charliebot_compat::responses;
use charliebot_services::FeatureContext;
use serde::Deserialize;
use serde_json::json;

use super::languages;
use super::live::{self, OpenedSession};
use crate::config::{VOICE_SECTION_KEY, VoiceSettings};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TalkRequest {
  /// The reply the session reads first, with its session's name first. Empty when there is none.
  #[serde(default)]
  text: String,
  /// The recent talk, passed to the session as its context. Empty when there is none.
  #[serde(default)]
  context: String,
}

pub(crate) async fn create_session(
  State(features): State<Arc<FeatureContext>>,
  ValidatedJson(request): ValidatedJson<TalkRequest>,
) -> Response {
  match open(&features, request).await {
    Ok(opened) => responses::fast_json(StatusCode::OK, &json!(opened)),
    Err((status, message)) => responses::fast_json(status, &json!({"error": message})),
  }
}

async fn open(
  features: &FeatureContext,
  request: TalkRequest,
) -> Result<OpenedSession, (StatusCode, String)> {
  let cfg = features
    .config
    .get()
    .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;
  let settings = cfg.section::<VoiceSettings>(VOICE_SECTION_KEY);
  let Some(talk) = &settings.talk else {
    return Err((StatusCode::BAD_REQUEST, "voice.talk is not set in config.yaml".to_string()));
  };
  let credentials = features
    .credentials
    .get()
    .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;
  let key = credentials
    .require(&talk.credential.section, &talk.credential.field)
    .map_err(|error| (StatusCode::BAD_REQUEST, error.to_string()))?;
  let instruction =
    live::instruction(languages::texts(&settings.languages), &request.text, &request.context);
  live::open(talk, &key, &instruction)
    .await
    .map_err(|message| (StatusCode::BAD_GATEWAY, live::scrub(&message, &key)))
}
