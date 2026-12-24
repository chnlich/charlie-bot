//! The request bodies of the `web` verbs. Each struct serializes the keys the web routes read, in the order the verb
//! sends them; an optional key is omitted when the verb did not set it.

use serde::Serialize;
use serde_json::Value;

/// A session's text: the unread check, and the status or reply post that follows it.
#[derive(Serialize)]
pub struct SessionText<'a> {
  pub session_id: &'a str,
  pub text: &'a str,
}

/// The reply post: the session's text, the reason a non-default language is kept, and whether the reach read answered
/// `digest`.
#[derive(Serialize)]
pub struct ReplyRequest<'a> {
  pub session_id: &'a str,
  pub text: &'a str,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub keep_language: Option<&'a str>,
  #[serde(skip_serializing_if = "std::ops::Not::not")]
  pub digest: bool,
}

/// One cold read's record: the read's name, the backend that answered, and either the text it judged with its answer
/// or the code findings it raised. An `item` replaces the text for a read of one waiting item or settle entry.
#[derive(Serialize)]
pub struct ColdReadCheck<'a> {
  pub session_id: &'a str,
  pub name: &'a str,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub text: Option<&'a str>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub item: Option<&'a Value>,
  pub backend: &'a str,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub findings: Option<&'a [String]>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub answer: Option<&'a str>,
}

/// The status confirm post: the session alone.
#[derive(Serialize)]
pub struct SessionOnly<'a> {
  pub session_id: &'a str,
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::{json, to_value};

  #[test]
  fn a_findings_check_omits_the_answer_and_keeps_the_key_order() {
    let findings = vec!["x".to_string()];
    let body = to_value(ColdReadCheck {
      session_id: "s",
      name: "reply",
      text: Some("t"),
      item: None,
      backend: "code-assertions",
      findings: Some(&findings),
      answer: None,
    })
    .unwrap();
    assert_eq!(
      body,
      json!({"session_id": "s", "name": "reply", "text": "t", "backend": "code-assertions", "findings": ["x"]})
    );
  }
}
