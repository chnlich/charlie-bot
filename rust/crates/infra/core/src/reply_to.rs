//! The `reply_to` field of a draft: the Slack message an AI reply answers, with the sources a colleague can open.
//!
//! The field is optional. A draft without it is an ordinary draft, and the auto-reply list leaves it out.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Where the asking message was posted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Place {
  PublicChannel,
  PrivateChannel,
  GroupDm,
  Dm,
}

/// Whether the draft answers the asker, or holds the question for the operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
  Answer,
  NeedsOperator,
}

/// The asking message of a draft. `text` is the asker's message as posted, so the list can show it without a Slack call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplyTo {
  pub channel: String,
  pub ts: String,
  /// The display name of the person who asked, as the list shows it. No user id is stored: `channel` and `ts` find the
  /// message.
  pub asker: String,
  pub text: String,
  pub place: Place,
  pub kind: Kind,
  pub sources: Vec<String>,
  /// The Slack times of the messages the draft's decision covered: the asker's messages in the burst, as Slack's
  /// timestamps. A later trigger that one of them names is decided by this draft, so it is read no more.
  pub covered: Vec<String>,
}

impl ReplyTo {
  /// Refuses what serde cannot check: the ids are not empty, the `ts` is a Slack timestamp, and each source is an
  /// http or https link.
  pub fn validate(&self) -> Result<(), String> {
    for (name, value) in [("channel", &self.channel), ("ts", &self.ts), ("asker", &self.asker)] {
      if value.trim().is_empty() {
        return Err(format!("reply_to.{name} is empty"));
      }
    }
    if self.ts.parse::<f64>().is_err() {
      return Err(format!("reply_to.ts is not a Slack timestamp: {}", self.ts));
    }
    if self.covered.is_empty() {
      return Err("reply_to.covered is empty".to_string());
    }
    for ts in &self.covered {
      if ts.parse::<f64>().is_err() {
        return Err(format!("reply_to.covered entry is not a Slack timestamp: {ts}"));
      }
    }
    for source in &self.sources {
      if !(source.starts_with("https://") || source.starts_with("http://")) {
        return Err(format!("reply_to.sources entry is not an http link: {source}"));
      }
    }
    Ok(())
  }
}

/// The value the `draft_registered` event carries for an optional `reply_to`: the validated object, or null.
pub fn event_value(reply_to: Option<ReplyTo>) -> Result<Value, String> {
  let Some(reply_to) = reply_to else {
    return Ok(Value::Null);
  };
  reply_to.validate()?;
  serde_json::to_value(&reply_to).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::*;

  #[test]
  fn a_reply_to_with_a_non_http_source_is_refused() {
    let value = json!({
      "channel": "C1", "ts": "1.2", "asker": "Colleague A", "text": "hi", "place": "dm",
      "kind": "answer", "sources": ["file:///etc/passwd"], "covered": ["1.2"],
    });
    let reply_to: ReplyTo = serde_json::from_value(value).unwrap();
    let error = reply_to.validate().unwrap_err();
    assert!(error.contains("not an http link"), "{error}");
  }

  #[test]
  fn a_reply_to_with_a_non_numeric_ts_is_refused() {
    let value = json!({
      "channel": "C1", "ts": "yesterday", "asker": "Colleague A", "text": "hi", "place": "dm",
      "kind": "answer", "sources": [], "covered": ["1.2"],
    });
    let reply_to: ReplyTo = serde_json::from_value(value).unwrap();
    let error = reply_to.validate().unwrap_err();
    assert!(error.contains("not a Slack timestamp"), "{error}");
  }

  #[test]
  fn an_unknown_place_is_refused_by_the_schema() {
    let value = json!({
      "channel": "C1", "ts": "1.2", "asker": "Colleague A", "text": "hi", "place": "moon",
      "kind": "answer", "sources": [], "covered": ["1.2"],
    });
    assert!(serde_json::from_value::<ReplyTo>(value).is_err());
  }
}
