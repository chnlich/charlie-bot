//! The `voice.talk` block's schema: the fields the file writes and the check that makes them whole. It names no other
//! voice module, so the voice config can hold the block without a module cycle.

use std::collections::BTreeMap;

use charliebot_core::config::{CREDENTIAL_KEY, VOICE_TALK_TRIAL_CREDENTIAL_PATH};
use charliebot_core::text_repr;
use serde::de::IgnoredAny;
use serde::{Deserialize, Serialize};
use serde_yaml::Value;

use crate::transcription_session::CredentialRef;

/// The `voice.talk` block once it is whole.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct TalkSettings {
  /// The `voice.talk.trial` key. Without it there is no talk.
  pub(crate) trial: Option<TrialSettings>,
  /// The block's other keys, in name order. Nothing reads their values; the server names them at its start.
  #[serde(skip)]
  pub(crate) unread_keys: Vec<String>,
}

/// The `voice.talk.trial` block once it is whole. Every field is required inside it.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct TrialSettings {
  /// The session whose Talk tab runs the trial, and whose turns follow the trial's rules.
  pub(crate) session: String,
  /// The live voice model.
  pub(crate) model: String,
  /// The full `wss://` URL of the live service's socket.
  pub(crate) endpoint: String,
  /// The `section.field` credential that holds the service's key.
  pub(crate) credential: CredentialRef,
  /// Whether another voice's utterances are kept from the service (`gate`). Off when not set.
  pub(crate) enable_speaker_gate: bool,
  /// The text model that says whom an utterance is for, after another voice spoke (`judge`). Off when not set.
  pub(crate) judge: Option<JudgeSettings>,
}

/// The `voice.talk.trial.judge` block once it is whole. Its calls carry the trial's credential.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct JudgeSettings {
  pub(crate) model: String,
  /// The full URL of an OpenAI chat-completions route.
  pub(crate) endpoint: String,
  /// Whether a dropped utterance is transcribed and its words are given to the judge. Off when not set.
  pub(crate) enable_passenger_words: bool,
  /// The value sent as the `x-litellm-tags` request header; `None` sends no such header.
  pub(crate) litellm_tags: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawJudgeSettings {
  #[serde(default)]
  model: Option<Value>,
  #[serde(default)]
  endpoint: Option<Value>,
  #[serde(default)]
  enable_passenger_words: bool,
  #[serde(default)]
  litellm_tags: Option<Value>,
}

/// The non-empty string that `voice.talk.trial.<name>` holds.
fn field(name: &str, value: Option<Value>) -> Result<String, String> {
  match value {
    None => Err(format!("voice.talk.trial.{name} is not set in config.yaml")),
    Some(Value::String(text)) if !text.trim().is_empty() => Ok(text.trim().to_string()),
    Some(_) => Err(format!("voice.talk.trial.{name} must be a non-empty string")),
  }
}

impl TryFrom<RawJudgeSettings> for JudgeSettings {
  type Error = String;

  fn try_from(raw: RawJudgeSettings) -> Result<Self, String> {
    let model = field("judge.model", raw.model)?;
    let endpoint = field("judge.endpoint", raw.endpoint)?;
    if !endpoint.starts_with("https://") {
      return Err(format!(
        "voice.talk.trial.judge.endpoint must be an https:// URL, got {}",
        text_repr::str_repr(&endpoint)
      ));
    }
    let litellm_tags = match raw.litellm_tags {
      None => None,
      Some(Value::String(tags)) => {
        let tags = tags.trim().to_string();
        (!tags.is_empty()).then_some(tags)
      }
      Some(_) => {
        return Err("voice.talk.trial.judge.litellm_tags must be a string".to_string());
      }
    };
    Ok(Self { model, endpoint, enable_passenger_words: raw.enable_passenger_words, litellm_tags })
  }
}

/// The `voice.talk.trial` block as the file writes it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTrialSettings {
  #[serde(default)]
  session: Option<Value>,
  #[serde(default)]
  model: Option<Value>,
  #[serde(default)]
  endpoint: Option<Value>,
  #[serde(default)]
  credential: Option<Value>,
  #[serde(default)]
  enable_speaker_gate: bool,
  #[serde(default)]
  judge: Option<RawJudgeSettings>,
}

impl TryFrom<RawTrialSettings> for TrialSettings {
  type Error = String;

  fn try_from(raw: RawTrialSettings) -> Result<Self, String> {
    let session = field("session", raw.session)?;
    let model = field("model", raw.model)?;
    let endpoint = field("endpoint", raw.endpoint)?;
    if !endpoint.starts_with("wss://") {
      return Err(format!(
        "voice.talk.trial.endpoint must be a wss:// URL, got {}",
        text_repr::str_repr(&endpoint)
      ));
    }
    let credential = field(CREDENTIAL_KEY, raw.credential)?;
    let credential = CredentialRef::parse(&credential).ok_or_else(|| {
      format!(
        "{VOICE_TALK_TRIAL_CREDENTIAL_PATH} must be section.field, got {}",
        text_repr::str_repr(&credential)
      )
    })?;
    let judge = raw.judge.map(JudgeSettings::try_from).transpose()?;
    let enable_speaker_gate = raw.enable_speaker_gate;
    Ok(Self { session, model, endpoint, credential, enable_speaker_gate, judge })
  }
}

/// The block as the file writes it. [`TalkSettings::try_from`] checks it into [`TalkSettings`].
#[derive(Deserialize)]
pub(crate) struct RawTalkSettings {
  /// The `voice.talk.trial` key.
  #[serde(default)]
  trial: Option<RawTrialSettings>,
  /// Every other key: a block that an older release wrote still loads.
  #[serde(flatten)]
  unread: BTreeMap<String, IgnoredAny>,
}

impl TryFrom<RawTalkSettings> for TalkSettings {
  type Error = String;

  fn try_from(raw: RawTalkSettings) -> Result<Self, String> {
    let trial = raw.trial.map(TrialSettings::try_from).transpose()?;
    Ok(Self { trial, unread_keys: raw.unread.into_keys().collect() })
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn parse(block: &str) -> Result<TalkSettings, String> {
    let raw: RawTalkSettings = serde_yaml::from_str(block).map_err(|error| error.to_string())?;
    TalkSettings::try_from(raw)
  }

  const TRIAL: &str = "trial:\n  session: s-1\n  model: m\n  endpoint: wss://synthetic.invalid/live\n  credential: gemini.api_key\n  enable_speaker_gate: true\n";

  #[test]
  fn each_missing_trial_field_fails_the_parse_and_names_it() {
    let whole = parse(TRIAL).expect("the trial parses");
    let trial = whole.trial.expect("trial");
    assert_eq!(trial.session, "s-1");
    assert!(trial.enable_speaker_gate);
    for field in ["session", "model", "endpoint", "credential"] {
      let without: String = TRIAL
        .lines()
        .filter(|line| !line.trim_start().starts_with(field))
        .map(|line| format!("{line}\n"))
        .collect();
      let error = parse(&without).expect_err("a field is missing");
      assert_eq!(error, format!("voice.talk.trial.{field} is not set in config.yaml"));
    }
    let error = parse(&TRIAL.replace("wss://", "https://")).expect_err("https is not a socket URL");
    assert!(error.starts_with("voice.talk.trial.endpoint must be a wss:// URL"), "{error}");
  }

  #[test]
  fn the_judges_optional_tags_load_and_a_blank_one_is_unset() {
    let judge = |extra: &str| {
      let block = format!(
        "{TRIAL}  judge:\n    model: judge-model\n    endpoint: https://judge.example/v1/chat/completions\n{extra}"
      );
      parse(&block).expect("the trial parses").trial.expect("trial").judge.expect("judge")
    };
    assert_eq!(judge("").litellm_tags, None);
    assert_eq!(
      judge("    litellm_tags: first-party\n").litellm_tags.as_deref(),
      Some("first-party")
    );
    assert_eq!(judge("    litellm_tags: \"  \"\n").litellm_tags, None);
    parse(&format!(
      "{TRIAL}  judge:\n    model: judge-model\n    endpoint: https://judge.example/v1/chat/completions\n    litellm_tags: 42\n"
    ))
    .expect_err("a non-string tags value fails the parse");
  }
}
