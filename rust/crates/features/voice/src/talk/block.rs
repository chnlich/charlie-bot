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
  /// entries and tab stay hidden.
  pub(crate) session: Option<String>,
  /// The model that speaks a waiting message back at `endpoint`: the `voice.talk.speech_model` key. Unset, the talk
  /// entries and tab stay hidden.
  pub(crate) speech_model: Option<String>,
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
  /// The `voice.talk.session` key. Absent, the block has no default session and the talk entries stay hidden;
  /// present, it must be a non-empty session id.
  #[serde(default, deserialize_with = "session_id")]
  session: Option<String>,
  /// The `voice.talk.speech_model` key. Absent, the talk entries stay hidden; present, it must be a non-empty model
  /// name.
  #[serde(default, deserialize_with = "speech_model")]
  speech_model: Option<String>,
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
    Ok(Self {
      model,
      endpoint,
      credential,
      use_relay: raw.use_relay,
      session: raw.session,
      speech_model: raw.speech_model,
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

/// An optional name of the block as the file writes it: absent is `None`, which leaves the talk entries hidden; a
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
}
