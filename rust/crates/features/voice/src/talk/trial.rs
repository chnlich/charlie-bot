//! The server half of the trial talk (`voice.talk.trial`): a free-chat voice front with no tool, whose back is the
//! trial session. `POST /api/voice/talk/trial` answers the relay's path and the setup frame the page sends first, which
//! holds the front's instruction: the rules of `prompts/talk_front.md`, then the page of facts (`facts`). While a talk
//! runs the page's script calls it again and sends a changed instruction to the front; the call only reads, so it leaves
//! the open relay as it is. `/ws/talk/trial` relays to the service's socket through `live_relay`. Without the block both
//! answer 404.

use std::cmp::Reverse;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use charliebot_compat::responses;
use charliebot_core::event_types;
use charliebot_core::logging::VOICE_LOG_TARGET;
use charliebot_services::{FeatureContext, WebSocketRequest};
use charliebot_store::metadata::{SessionMetadata, SessionStatus, TaskProfile, UtcDateTime};
use charliebot_tasks::prompts::prompt_doc_path;
use futures_util::future::BoxFuture;
use serde_json::{Value, json};

use super::block::TrialSettings;
use super::facts::{self, OpenSession};
use super::gate::{Gate, HostScorer, Transcriber, talk_state};
use super::judge::passenger_transcriber;
use super::live_relay::{RELAY_LIFETIME, bridge, open_relay};
use super::settings::trial_of;
use crate::config::{VOICE_SECTION_KEY, VoiceSettings};
use crate::recording::OnlineBackendFactory;
use crate::transcription::gemini_transcription_hints;

/// The path the page opens the trial's relay at.
pub(crate) const TRIAL_RELAY_PATH: &str = "/ws/talk/trial";
/// The rules of the front, a prompt document of the checkout.
const FRONT_RULES: &str = "talk_front.md";
/// How much the front thinks before it answers. With none set, the service's model at times speaks its reasoning aloud
/// and says more that nothing told it.
const FRONT_THINKING_LEVEL: &str = "low";

/// The rules with the person's name at `{user_name}`. Without one they say 「用户」, with no space around it. The page
/// fills its notes the same way (talk-trial-frames.js).
fn fill_name(rules: &str, user_name: Option<&str>) -> String {
  const MARK: &str = "{user_name}";
  match user_name {
    Some(name) => rules.replace(MARK, name),
    None => [" {user_name} ", " {user_name}", "{user_name} ", MARK]
      .iter()
      .fold(rules.to_string(), |text, spaced| text.replace(spaced, "用户")),
  }
}

/// The front's instruction: its rules, then the page of facts.
fn instruction(rules: &str, user_name: Option<&str>, page: &str) -> String {
  format!("{}\n\n{page}", fill_name(rules.trim_end(), user_name))
}

/// The first frame the page sends on the relay: the service's own speech detection is off, so the page marks the
/// start and the end of the person's speech. `voice` gives the transcript of that speech its vocabulary and languages:
/// the back reads only the transcript.
fn setup_frame(model: &str, instruction: &str, voice: &VoiceSettings) -> Value {
  let model =
    if model.starts_with("models/") { model.to_string() } else { format!("models/{model}") };
  json!({"setup": {
    "model": model,
    "generationConfig": {
      "responseModalities": ["AUDIO"],
      "thinkingConfig": {"thinkingLevel": FRONT_THINKING_LEVEL},
    },
    "systemInstruction": {"parts": [{"text": instruction}]},
    "inputAudioTranscription": gemini_transcription_hints(&voice.vocabulary, &voice.languages),
    "outputAudioTranscription": {},
    "realtimeInputConfig": {"automaticActivityDetection": {"disabled": true}},
  }})
}

/// The open sessions other than the trial session, newest activity first.
fn open_sessions(
  features: &FeatureContext,
  trial: &TrialSettings,
) -> anyhow::Result<Vec<OpenSession>> {
  // The store's kept rows, shared: a copy of every active row would be made only to read two fields of some.
  let (rows, _) = features.store.load_session_metas_versioned(Some(SessionStatus::Active))?;
  let archived = features.store.derived_archived_ids()?;
  let archived: HashSet<&str> = archived.iter().map(String::as_str).collect();
  let mut metas: Vec<&SessionMetadata> = rows.iter().map(AsRef::as_ref).collect();
  metas.sort_by_key(|meta| Reverse(meta.updated_at.into_inner()));
  let mut open = Vec::new();
  for meta in metas {
    if meta.profile != TaskProfile::Manager
      || meta.id == trial.session
      || archived.contains(meta.id.as_str())
      || features.store.task_state(&meta.id)? != "open"
    {
      continue;
    }
    let now = meta
      .extra
      .get(event_types::WEB_STATUS)
      .and_then(|status| status["now"].as_str())
      .map(|now| now.replace('\n', " "));
    open.push(OpenSession { name: meta.name.clone(), now });
  }
  Ok(open)
}

/// The `voice.talk.trial` block, or `None`.
pub(super) fn trial_settings(features: &FeatureContext) -> Result<Option<TrialSettings>, String> {
  let cfg = features.config.get().map_err(|error| error.to_string())?;
  Ok(trial_of(&cfg))
}

async fn open(features: &Arc<FeatureContext>, trial: &TrialSettings) -> anyhow::Result<Value> {
  let path = features.services.repo_root.served_path(&prompt_doc_path(FRONT_RULES));
  let rules = std::fs::read_to_string(&path)
    .map_err(|error| anyhow::anyhow!("read {}: {error}", path.display()))?;
  let read = features.hooks.session_news_reader()?;
  let mut items = read(Arc::clone(features), trial.session.clone(), None).await?.items;
  facts::sort_items(&mut items, &trial.session);
  let work = {
    let store = Arc::clone(&features.store);
    let session = trial.session.clone();
    tokio::task::spawn_blocking(move || {
      facts::read_work(&store.load_all_facts_shared_sync(&session)?, UtcDateTime::now())
    })
    .await??
  };
  let page = facts::page(&items, &open_sessions(features, trial)?, &work);
  let cfg = features.config.get()?;
  let text = instruction(&rules, cfg.ui.user_name.as_deref(), &page);
  let voice = cfg.section::<VoiceSettings>(VOICE_SECTION_KEY);
  let setup = setup_frame(&trial.model, &text, voice);
  // The page holds answers for the judge's verdicts only when a judge can give them.
  let judge = trial.judge.is_some() && trial.enable_speaker_gate;
  Ok(json!({"url": TRIAL_RELAY_PATH, "setup": setup, "judge": judge}))
}

pub(crate) async fn create_session(State(features): State<Arc<FeatureContext>>) -> Response {
  let answer =
    |status: StatusCode, message: String| responses::fast_json(status, &json!({"error": message}));
  match trial_settings(&features) {
    Ok(None) => StatusCode::NOT_FOUND.into_response(),
    Ok(Some(trial)) => match open(&features, &trial).await {
      Ok(body) => responses::fast_json(StatusCode::OK, &body),
      Err(error) => answer(StatusCode::INTERNAL_SERVER_ERROR, format!("{error:#}")),
    },
    Err(message) => answer(StatusCode::INTERNAL_SERVER_ERROR, message),
  }
}

/// The talk the page names in the socket's query, beside any access token, so the gate's state outlives the talk's
/// reconnects. Empty when it names none.
fn talk_of(query: &str) -> &str {
  query.split('&').find_map(|pair| pair.strip_prefix("talk=")).unwrap_or_default()
}

/// `GET /ws/talk/trial`: the page's socket to the trial's live service. The settings and the key are read as the page
/// connects.
pub(crate) fn relay_handler(
  features: Arc<FeatureContext>,
  request: WebSocketRequest,
) -> BoxFuture<'static, Response> {
  Box::pin(async move {
    let talk = talk_of(&request.query).to_string();
    let target = relay_target(&features);
    let (url, key, gate_parts) = match target {
      Ok(Some(target)) => target,
      Ok(None) => return StatusCode::NOT_FOUND.into_response(),
      Err(message) => {
        tracing::error!(target: VOICE_LOG_TARGET, error = %message, "talk_trial_relay_refused");
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
      }
    };
    let gate = gate_parts.map(|(home, words)| {
      Gate::new(Arc::new(HostScorer { home }), talk_state(&talk)).with_passenger_words(words)
    });
    request.upgrade.max_message_size(16 * 1024 * 1024).on_upgrade(move |socket| async move {
      bridge(socket, &url, &key, open_relay(), RELAY_LIFETIME, gate).await
    })
  })
}

/// With the speaker gate on: the home that holds its model and profile, and what transcribes a dropped utterance.
type GateParts = (PathBuf, Option<Arc<dyn Transcriber>>);

/// The service's URL, the key and the gate's parts; `None` without the block.
fn relay_target(
  features: &FeatureContext,
) -> Result<Option<(String, String, Option<GateParts>)>, String> {
  let Some(trial) = trial_settings(features)? else { return Ok(None) };
  let credentials = features.credentials.get().map_err(|error| error.to_string())?;
  let key = credentials
    .require(&trial.credential.section, &trial.credential.field)
    .map_err(|error| error.to_string())?;
  let cfg = features.config.get().map_err(|error| error.to_string())?;
  let voice = cfg.section::<VoiceSettings>(VOICE_SECTION_KEY);
  let gate = if trial.enable_speaker_gate {
    let words = passenger_transcriber(&trial, &OnlineBackendFactory, voice, &credentials)?;
    Some((cfg.charliebot_home.clone(), words))
  } else {
    None
  };
  Ok(Some((trial.endpoint, key, gate)))
}

#[cfg(test)]
mod tests {
  use super::*;

  const RULES: &str = include_str!("../../../../../../prompts/talk_front.md");

  fn expected_instruction(listener: &str) -> String {
    let (start, end) = RULES.trim_end().split_once("{user_name}").expect("the rules name the user");
    let start = start.strip_suffix(' ').unwrap();
    let end = end.strip_prefix(' ').unwrap();
    format!("{start}{listener}{end}\n\npage")
  }

  #[test]
  fn the_rules_name_the_configured_user() {
    let text = instruction(RULES, Some("Robin"), "page");
    assert_eq!(text, expected_instruction(" Robin "));
  }

  #[test]
  fn the_rules_of_an_unnamed_user_hold_no_space_around_the_word_for_them() {
    let text = instruction(RULES, None, "page");
    assert_eq!(text, expected_instruction("用户"));
  }

  #[test]
  fn the_talk_is_named_beside_an_access_token() {
    assert_eq!(talk_of("talk=a1"), "a1");
    assert_eq!(talk_of("token=k&talk=a1"), "a1");
    assert_eq!(talk_of("token=k"), "");
  }

  #[test]
  fn only_the_rules_are_filled() {
    let text = instruction("rules for {user_name}", Some("Robin"), "- {user_name}");
    assert_eq!(text, "rules for Robin\n\n- {user_name}");
  }

  #[test]
  fn the_setup_frame_turns_the_services_speech_detection_off_and_gives_no_tool() {
    let voice: VoiceSettings =
      serde_json::from_value(json!({"vocabulary": ["Ada"], "languages": ["zh"]})).unwrap();
    let frame = setup_frame("gemini-4-live", "be brief", &voice);
    assert_eq!(
      frame["setup"]["inputAudioTranscription"],
      json!({"languageCodes": ["cmn-Hans-CN"], "customVocabulary": ["Ada"]})
    );
    assert_eq!(frame["setup"]["model"], "models/gemini-4-live");
    assert_eq!(
      frame["setup"]["realtimeInputConfig"]["automaticActivityDetection"]["disabled"],
      true
    );
    assert!(frame["setup"].get("tools").is_none());
    assert_eq!(frame["setup"]["generationConfig"]["thinkingConfig"]["thinkingLevel"], "low");
  }
}
