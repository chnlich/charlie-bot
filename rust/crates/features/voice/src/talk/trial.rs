//! The server half of the trial talk (`voice.talk.trial`): a free-chat voice front with no tool, whose back is the
//! trial session. `POST /api/voice/talk/trial` answers the relay's path and the setup frame the page sends first, which
//! holds the front's instruction: the rules of `prompts/talk_front.md`, the open sessions with their status `now`, and
//! the recent talk. The answer also gives `ui.user_name`, which the page puts into its notes to the front.
//! `/ws/talk/trial` relays to the service's socket through `live_relay`. Without the block both answer 404.

use std::cmp::Reverse;
use std::collections::HashSet;
use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use charliebot_compat::responses;
use charliebot_core::event_types;
use charliebot_core::logging::VOICE_LOG_TARGET;
use charliebot_services::{FeatureContext, WebSocketRequest};
use charliebot_store::CompactValue;
use charliebot_store::metadata::{SessionMetadata, SessionStatus, TaskProfile, UtcDateTime};
use charliebot_tasks::prompts::prompt_doc_path;
use futures_util::future::BoxFuture;
use serde_json::{Value, json};
use time::Duration;

use super::block::TrialSettings;
use super::live_relay::{RELAY_LIFETIME, bridge, open_relay};
use super::settings::trial_of;
use crate::config::{VOICE_SECTION_KEY, VoiceSettings};
use crate::transcription::gemini_transcription_hints;

/// The path the page opens the trial's relay at.
pub(crate) const TRIAL_RELAY_PATH: &str = "/ws/talk/trial";
/// The rules of the front, a prompt document of the checkout.
const FRONT_RULES: &str = "talk_front.md";
/// How much the front thinks before it answers. With none set, the service's model at times speaks its reasoning aloud
/// and says more that nothing told it.
const FRONT_THINKING_LEVEL: &str = "low";
/// The most characters the open sessions take in the instruction.
const SESSIONS_BUDGET: usize = 3000;
/// The most characters the recent talk takes in the instruction.
const TALK_BUDGET: usize = 1500;
/// The log lines of the trial session that are read for the recent talk.
const TALK_EVENTS: usize = 600;

/// An open session as the instruction names it.
struct OpenSession {
  name: String,
  now: Option<String>,
}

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

/// The front's instruction. `sessions` come newest activity first and `talk` oldest first; each part keeps within its
/// budget, so the sessions drop from the oldest end and the talk from its start.
fn instruction(
  rules: &str,
  user_name: Option<&str>,
  sessions: &[OpenSession],
  talk: &[String],
) -> String {
  let mut status = String::new();
  for session in sessions {
    let line = match &session.now {
      Some(now) => format!("- {}：{}\n", session.name, now),
      None => format!("- {}\n", session.name),
    };
    if status.chars().count() + line.chars().count() > SESSIONS_BUDGET {
      break;
    }
    status.push_str(&line);
  }
  let mut recent: Vec<&str> = Vec::new();
  let mut used = 0;
  for line in talk.iter().rev() {
    used += line.chars().count() + 1;
    if used > TALK_BUDGET {
      break;
    }
    recent.push(line);
  }
  recent.reverse();
  let mut text = format!("{}\n\n【你知道的事】\n{status}", fill_name(rules.trim_end(), user_name));
  if !recent.is_empty() {
    text.push_str("\n【最近的对话】（User 是他说的，Voice 是你说的）\n");
    text.push_str(&recent.join("\n"));
  }
  text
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

/// The talk's lines, oldest first: the lines of the trial session's `input_mode: talk` messages.
fn recent_talk(features: &FeatureContext, session: &str) -> anyhow::Result<Vec<String>> {
  let (events, _, _) = features.store.load_chat_events_tail(session, TALK_EVENTS)?;
  continuous_talk(&events, UtcDateTime::now())
}

fn continuous_talk(events: &[CompactValue], mut later: UtcDateTime) -> anyhow::Result<Vec<String>> {
  let mut lines = Vec::new();
  for event in events.iter().rev() {
    let field = |name: &str| event.get(name).and_then(CompactValue::as_str);
    if field("type") != Some(event_types::USER) || field(event_types::INPUT_MODE) != Some("talk") {
      continue;
    }
    let Some(timestamp) = field("timestamp") else { break };
    let at = UtcDateTime::parse(timestamp)?;
    if later.into_inner() - at.into_inner() > Duration::minutes(10) {
      break;
    }
    later = at;
    lines.extend(field("content").unwrap_or_default().lines().rev().map(str::to_string));
  }
  lines.reverse();
  Ok(lines)
}

/// The `voice.talk.trial` block, or `None`.
pub(super) fn trial_settings(features: &FeatureContext) -> Result<Option<TrialSettings>, String> {
  let cfg = features.config.get().map_err(|error| error.to_string())?;
  Ok(trial_of(&cfg))
}

fn open(features: &FeatureContext, trial: &TrialSettings) -> anyhow::Result<Value> {
  let path = features.services.repo_root.served_path(&prompt_doc_path(FRONT_RULES));
  let rules = std::fs::read_to_string(&path)
    .map_err(|error| anyhow::anyhow!("read {}: {error}", path.display()))?;
  let cfg = features.config.get()?;
  let user_name = cfg.ui.user_name.as_deref();
  let text = instruction(
    &rules,
    user_name,
    &open_sessions(features, trial)?,
    &recent_talk(features, &trial.session)?,
  );
  let voice = cfg.section::<VoiceSettings>(VOICE_SECTION_KEY);
  let setup = setup_frame(&trial.model, &text, voice);
  Ok(json!({"url": TRIAL_RELAY_PATH, "setup": setup, "user_name": user_name}))
}

pub(crate) async fn create_session(State(features): State<Arc<FeatureContext>>) -> Response {
  let answer =
    |status: StatusCode, message: String| responses::fast_json(status, &json!({"error": message}));
  match trial_settings(&features) {
    Ok(None) => StatusCode::NOT_FOUND.into_response(),
    Ok(Some(trial)) => match open(&features, &trial) {
      Ok(body) => responses::fast_json(StatusCode::OK, &body),
      Err(error) => answer(StatusCode::INTERNAL_SERVER_ERROR, format!("{error:#}")),
    },
    Err(message) => answer(StatusCode::INTERNAL_SERVER_ERROR, message),
  }
}

/// `GET /ws/talk/trial`: the page's socket to the trial's live service. The settings and the key are read as the page
/// connects.
pub(crate) fn relay_handler(
  features: Arc<FeatureContext>,
  request: WebSocketRequest,
) -> BoxFuture<'static, Response> {
  Box::pin(async move {
    let target = relay_target(&features);
    let (url, key) = match target {
      Ok(Some(target)) => target,
      Ok(None) => return StatusCode::NOT_FOUND.into_response(),
      Err(message) => {
        tracing::error!(target: VOICE_LOG_TARGET, error = %message, "talk_trial_relay_refused");
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
      }
    };
    request.upgrade.max_message_size(16 * 1024 * 1024).on_upgrade(move |socket| async move {
      bridge(socket, &url, &key, open_relay(), RELAY_LIFETIME).await
    })
  })
}

/// The service's URL and the key, or `None` without the block.
fn relay_target(features: &FeatureContext) -> Result<Option<(String, String)>, String> {
  let Some(trial) = trial_settings(features)? else { return Ok(None) };
  let credentials = features.credentials.get().map_err(|error| error.to_string())?;
  let key = credentials
    .require(&trial.credential.section, &trial.credential.field)
    .map_err(|error| error.to_string())?;
  Ok(Some((trial.endpoint, key)))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn recent_talk_ends_at_the_first_long_gap() {
    let now = UtcDateTime::now();
    let line = |minutes| {
      let at = UtcDateTime::from(now.into_inner() - Duration::minutes(minutes));
      CompactValue::from(json!({
        "type": event_types::USER, "input_mode": "talk", "timestamp": at.to_str(),
        "content": format!("User: {minutes}\nVoice: ready")
      }))
    };
    assert!(continuous_talk(&[line(11)], now).unwrap().is_empty());
    let events = [51, 40, 32, 24, 16, 8, 0].map(line);
    let lines = continuous_talk(&events, now).unwrap();
    assert_eq!(lines.len(), 12);
    assert_eq!(lines[0], "User: 40");
    assert_eq!(lines[11], "Voice: ready");
  }

  fn session(name: &str, now: Option<&str>) -> OpenSession {
    OpenSession { name: name.to_string(), now: now.map(str::to_string) }
  }

  #[test]
  fn the_instruction_keeps_the_newest_sessions_and_talk_within_their_budgets() {
    let many: Vec<OpenSession> =
      (0..200).map(|i| session(&format!("s{i:03}"), Some(&"x".repeat(100)))).collect();
    let talk: Vec<String> = (0..200).map(|i| format!("User: line{i:03}")).collect();
    let text = instruction("rules", None, &many, &talk);
    assert!(text.starts_with("rules\n\n【你知道的事】\n- s000："), "{text}");
    assert!(!text.contains("s199"));
    assert!(text.contains("line199") && !text.contains("line000"));
    assert!(text.chars().count() < SESSIONS_BUDGET + TALK_BUDGET + 100);
  }

  const RULES: &str = include_str!("../../../../../../prompts/talk_front.md");

  fn expected_instruction(assistant: &str, listener: &str) -> String {
    let [start, middle, end] = RULES.trim_end().split("{user_name}").collect::<Vec<_>>()[..] else {
      panic!("expected two name slots");
    };
    let start = start.strip_suffix(' ').unwrap();
    let middle = middle.strip_prefix(' ').unwrap().strip_suffix(' ').unwrap();
    format!("{start}{assistant}{middle}{listener}{end}\n\n【你知道的事】\n")
  }

  #[test]
  fn the_rules_name_the_configured_user() {
    let text = instruction(RULES, Some("Robin"), &[], &[]);
    assert_eq!(text, expected_instruction(" Robin ", " Robin"));
  }

  #[test]
  fn the_rules_of_an_unnamed_user_hold_no_space_around_the_word_for_them() {
    let text = instruction(RULES, None, &[], &[]);
    assert_eq!(text, expected_instruction("用户", "用户"));
  }

  #[test]
  fn only_the_rules_are_filled() {
    let sessions = [session("{user_name}", Some("waits for {user_name}"))];
    let talk = ["User: {user_name}".to_string()];
    let text = instruction("rules", Some("Robin"), &sessions, &talk);
    assert!(text.contains("- {user_name}：waits for {user_name}\n"), "{text}");
    assert!(text.ends_with("\nUser: {user_name}"), "{text}");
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
