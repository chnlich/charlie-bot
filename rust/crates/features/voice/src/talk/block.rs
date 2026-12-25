//! The `voice.talk` block's schema: the fields the file writes and the check that makes them whole. It names no other
//! voice module, so the voice config can hold the block without a module cycle.

use charliebot_core::config::CREDENTIAL_KEY;
use charliebot_core::text_repr;
use serde::{Deserialize, Deserializer, Serialize};
use serde_yaml::Value;

use crate::transcription_session::CredentialRef;

/// The `voice.talk` block once it is whole.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct TalkSettings {
  /// The live model each talk session runs on: the `voice.talk.model` key.
  pub(crate) model: String,
  /// The API base the sessions are created under, an `https://` URL: the `voice.talk.endpoint` key. The socket URL
  /// is this base with `/interactions/live` after it.
  pub(crate) endpoint: String,
  /// The `section.field` credential that holds the key: the `voice.talk.credential` key.
  pub(crate) credential: CredentialRef,
  /// Whether the page's socket goes through the server's relay, which holds the key: the `voice.talk.use_relay` key.
  /// Off, the page connects to the live service with a token the server minted.
  pub(crate) use_relay: bool,
  /// The default main session the talk page opens and sends to: the `voice.talk.session` key. Unset, the talk
  /// Talk tab stays hidden.
  pub(crate) session: Option<String>,
  /// The model that speaks a waiting message back at `endpoint`: the `voice.talk.speech_model` key. Unset, the talk
  /// Talk tab stays hidden.
  pub(crate) speech_model: Option<String>,
  /// The trial of the free-chat talk, or `None`: the `voice.talk.trial` key. Without it nothing of the trial exists.
  pub(crate) trial: Option<TrialSettings>,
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
  /// The `voice.backends` key that transcribes each utterance for the back: the `voice.talk.trial.transcriber` key.
  /// Unset, the back reads the live model's own transcript.
  pub(crate) transcriber: Option<String>,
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
  transcriber: Option<Value>,
}

impl TryFrom<RawTrialSettings> for TrialSettings {
  type Error = String;

  fn try_from(raw: RawTrialSettings) -> Result<Self, String> {
    let field = |name: &str, value: Option<Value>| match value {
      None => Err(format!("voice.talk.trial.{name} is not set in config.yaml")),
      Some(Value::String(text)) if !text.trim().is_empty() => Ok(text.trim().to_string()),
      Some(_) => Err(format!("voice.talk.trial.{name} must be a non-empty string")),
    };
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
        "voice.talk.trial.credential must be section.field, got {}",
        text_repr::str_repr(&credential)
      )
    })?;
    let transcriber = raw.transcriber.map(|value| field("transcriber", Some(value))).transpose()?;
    Ok(Self { session, model, endpoint, credential, transcriber })
  }
}

/// The block as the file writes it. [`TalkSettings::try_from`] checks it into [`TalkSettings`].
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawTalkSettings {
  /// The `voice.talk.model` key.
  model: Option<String>,
  /// The `voice.talk.endpoint` key.
  endpoint: Option<String>,
  /// The `voice.talk.credential` key.
  credential: Option<String>,
  /// The `voice.talk.use_relay` key. Absent, the page connects with a token.
  #[serde(default)]
  use_relay: bool,
  /// The `voice.talk.session` key. Absent, the block has no default session and the Talk tab stays hidden;
  /// present, it must be a non-empty session id.
  #[serde(default, deserialize_with = "session_id")]
  session: Option<String>,
  /// The `voice.talk.speech_model` key. Absent, the Talk tab stays hidden; present, it must be a non-empty model
  /// name.
  #[serde(default, deserialize_with = "speech_model")]
  speech_model: Option<String>,
  /// The `voice.talk.trial` key.
  #[serde(default)]
  trial: Option<RawTrialSettings>,
}

impl TryFrom<RawTalkSettings> for TalkSettings {
  type Error = String;

  fn try_from(raw: RawTalkSettings) -> Result<Self, String> {
    let model = required("model", raw.model)?;
    let endpoint = required("endpoint", raw.endpoint)?;
    if !endpoint.starts_with("https://") {
      return Err(format!(
        "voice.talk.endpoint must be an https:// URL, got {}",
        text_repr::str_repr(&endpoint)
      ));
    }
    let credential = required(CREDENTIAL_KEY, raw.credential)?;
    let credential = CredentialRef::parse(&credential).ok_or_else(|| {
      format!(
        "voice.talk.credential must be section.field, got {}",
        text_repr::str_repr(&credential)
      )
    })?;
    let trial = raw.trial.map(TrialSettings::try_from).transpose()?;
    if trial.as_ref().is_some_and(|trial| Some(&trial.session) == raw.session.as_ref()) {
      return Err("voice.talk.trial.session must differ from voice.talk.session".to_string());
    }
    Ok(Self {
      model,
      endpoint,
      credential,
      use_relay: raw.use_relay,
      session: raw.session,
      speech_model: raw.speech_model,
      trial,
    })
  }
}

fn session_id<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
  D: Deserializer<'de>,
{
  optional_name(deserializer, "session", "a session id")
}

fn speech_model<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
  D: Deserializer<'de>,
{
  optional_name(deserializer, "speech_model", "a model name")
}

/// An optional name of the block as the file writes it: absent is `None`, which leaves the Talk tab hidden; a
/// present value must be a non-empty string, so an empty one fails the parse with the field named.
fn optional_name<'de, D>(
  deserializer: D,
  field: &str,
  kind: &str,
) -> Result<Option<String>, D::Error>
where
  D: Deserializer<'de>,
{
  let error = <D::Error as serde::de::Error>::custom;
  match Value::deserialize(deserializer)? {
    Value::String(name) if !name.trim().is_empty() => Ok(Some(name.trim().to_string())),
    Value::Null | Value::String(_) => {
      Err(error(format!("voice.talk.{field} is empty in config.yaml")))
    }
    _ => Err(error(format!("voice.talk.{field} must be {kind}"))),
  }
}

fn required(field: &str, value: Option<String>) -> Result<String, String> {
  value.ok_or_else(|| format!("voice.talk.{field} is not set in config.yaml"))
}

#[cfg(test)]
mod tests {
  use super::*;

  fn raw(extra: &str) -> RawTalkSettings {
    let text = format!(
      "model: synthetic-live\nendpoint: https://gateway.test/v1beta\ncredential: section.field\n{extra}"
    );
    serde_yaml::from_str(&text).expect("the block parses")
  }

  #[test]
  fn the_relay_switch_is_off_when_the_block_leaves_it_out() {
    let settings = TalkSettings::try_from(raw("")).expect("the block is whole");
    assert!(!settings.use_relay);
    let settings = TalkSettings::try_from(raw("use_relay: true\n")).expect("the block is whole");
    assert!(settings.use_relay);
  }

  const TRIAL: &str = "trial:\n  session: s-1\n  model: m\n  endpoint: wss://synthetic.invalid/live\n  credential: gemini.api_key\n";

  #[test]
  fn each_missing_trial_field_fails_the_parse_and_names_it() {
    assert!(TalkSettings::try_from(raw("")).expect("whole").trial.is_none());
    let whole = TalkSettings::try_from(raw(TRIAL)).expect("the trial parses");
    assert_eq!(whole.trial.expect("trial").session, "s-1");
    for field in ["session", "model", "endpoint", "credential"] {
      let without: String = TRIAL
        .lines()
        .filter(|line| !line.trim_start().starts_with(field))
        .map(|line| format!("{line}\n"))
        .collect();
      let error = TalkSettings::try_from(raw(&without)).expect_err("a field is missing");
      assert_eq!(error, format!("voice.talk.trial.{field} is not set in config.yaml"));
    }
    let error =
      TalkSettings::try_from(raw(&format!("session: s-1\n{TRIAL}"))).expect_err("today's session");
    assert_eq!(error, "voice.talk.trial.session must differ from voice.talk.session");
    let https = TRIAL.replace("wss://", "https://");
    let error = TalkSettings::try_from(raw(&https)).expect_err("https is not a socket URL");
    assert!(error.starts_with("voice.talk.trial.endpoint must be a wss:// URL"), "{error}");
  }
}
