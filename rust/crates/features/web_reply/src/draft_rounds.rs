//! The cold-read rounds of a draft card before it registers.
//!
//! A draft's body is read the way a web reply is read: the first read holds it on any finding, a finding on that read
//! leads to a second read, and the third submission registers it without a read (an
//! `[AI auto reply]` body then waits for the operator's click). The rounds are `reply_rounds::round_of`. A held read
//! is recorded as a `cold_read_check` named `draft` and keyed by the body's SHA-256, so a body counts only its own
//! reads. The draft record keeps no findings.

use axum::http::StatusCode;
use charliebot_core::event_types::COLD_READ_CHECK;
use charliebot_core::text_repr::sha256_hex;
use charliebot_services::FeatureContext;
use charliebot_store::{CompactValue, SESSION_NOT_FOUND_DETAIL};
use charliebot_tasks::cold_read;
use serde_json::{Value, json};

use crate::cold_read_record;
use crate::reply_history;
use crate::reply_rounds::{self, Round};
use crate::reply_shared::{DRAFT_SHA256, WebReplyError};

/// Whether a draft whose body is `text` still needs a cold read before it registers: `{"unread": bool}`. The third
/// submission after two held reads answers `false`. An unknown session is refused with 404.
pub(crate) async fn unread(
  features: &FeatureContext,
  session_id: &str,
  text: &str,
) -> Result<Value, WebReplyError> {
  require_session(features, session_id).await?;
  if text.trim().is_empty() {
    return Err(WebReplyError::refused(StatusCode::UNPROCESSABLE_ENTITY, "draft body is empty"));
  }
  let digest = sha256_hex(text);
  let events = reply_history::facts_of_types(features, session_id, &[COLD_READ_CHECK]).await?;
  let records: Vec<reply_rounds::CheckRecord> = events
    .iter()
    .filter(|event| is_draft_model_read(event, &digest))
    .map(reply_rounds::check_record_of)
    .collect();
  Ok(json!({ "unread": matches!(reply_rounds::round_of(&records), Round::Read { .. }) }))
}

/// Record one held cold read of the draft body `text`, with its findings and the answer that gave them.
pub(crate) async fn record_check(
  features: &FeatureContext,
  session_id: &str,
  text: &str,
  backend: &str,
  findings: &[String],
  answer: &str,
) -> Result<Value, WebReplyError> {
  require_session(features, session_id).await?;
  let digest = sha256_hex(text);
  cold_read_record::record(
    features,
    session_id,
    cold_read_record::CheckRecord {
      name: cold_read::DRAFT,
      backend,
      answer: Some(answer),
      digest_field: DRAFT_SHA256,
      digest: &digest,
      findings: Some(findings),
      passed: None,
      run: None,
      link: None,
      target: None,
    },
  )
  .await?;
  Ok(json!({ DRAFT_SHA256: digest }))
}

/// Whether a cold-read event is a model read of the draft body with digest `digest`: one that carries an answer.
fn is_draft_model_read(event: &CompactValue, digest: &str) -> bool {
  cold_read_record::cold_read_record_name(event) == Some(cold_read::DRAFT)
    && event.get(DRAFT_SHA256).and_then(CompactValue::as_str) == Some(digest)
    && event.get("answer").and_then(CompactValue::as_str).is_some()
}

async fn require_session(features: &FeatureContext, session_id: &str) -> Result<(), WebReplyError> {
  features
    .store
    .get_session(session_id)
    .await?
    .map(|_| ())
    .ok_or_else(|| WebReplyError::refused(StatusCode::NOT_FOUND, SESSION_NOT_FOUND_DETAIL))
}

#[cfg(test)]
mod tests {
  use axum::http::{Method, StatusCode};
  use charliebot_store::SESSION_NOT_FOUND_DETAIL;
  use serde_json::json;

  use crate::test_support::Home;

  const DRAFT: &str = "这个开关先关掉，等我确认再说。";
  const ANSWER: &str = "(2) 开关未解释。\n(6) none";

  #[tokio::test]
  async fn a_held_draft_is_read_again_and_its_third_submission_registers() {
    let home = Home::new();
    let sid = home.manager("session", None).await;
    let unread = |text: &'static str| json!({"session_id": sid, "text": text});

    let (status, body) =
      home.send(Method::POST, "/api/internal/web/draft/unread", Some(unread(DRAFT))).await;
    assert_eq!((status, body), (StatusCode::OK, json!({"unread": true})));

    let held = json!({
      "session_id": sid,
      "name": "draft",
      "text": DRAFT,
      "backend": "probe",
      "findings": ["开关未解释"],
      "answer": ANSWER,
    });
    let (status, body) =
      home.send(Method::POST, "/api/internal/web/cold-read-check", Some(held.clone())).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["draft_sha256"].as_str().unwrap().len(), 64);

    // The second submission is read again, and a held second read leaves the third submission to register.
    let (status, body) =
      home.send(Method::POST, "/api/internal/web/draft/unread", Some(unread(DRAFT))).await;
    assert_eq!((status, body), (StatusCode::OK, json!({"unread": true})));
    let (status, _) =
      home.send(Method::POST, "/api/internal/web/cold-read-check", Some(held)).await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) =
      home.send(Method::POST, "/api/internal/web/draft/unread", Some(unread(DRAFT))).await;
    assert_eq!((status, body), (StatusCode::OK, json!({"unread": false})));

    // The counts are keyed by the body: another draft starts at its first read, and a web reply of the same text
    // is not counted as a draft read.
    let (status, body) =
      home.send(Method::POST, "/api/internal/web/draft/unread", Some(unread("另一张草稿。"))).await;
    assert_eq!((status, body), (StatusCode::OK, json!({"unread": true})));
    let (status, body) = home
      .send(
        Method::POST,
        "/api/internal/web/reply/unread",
        Some(json!({"session_id": sid, "text": DRAFT})),
      )
      .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["round"], json!(1));
  }

  #[tokio::test]
  async fn the_draft_routes_refuse_an_unknown_session_and_a_record_without_its_model_read() {
    let home = Home::new();
    let sid = home.manager("session", None).await;

    let (status, body) = home
      .send(
        Method::POST,
        "/api/internal/web/draft/unread",
        Some(json!({"session_id": "no-such", "text": DRAFT})),
      )
      .await;
    assert_eq!(
      (status, body),
      (StatusCode::NOT_FOUND, json!({"detail": SESSION_NOT_FOUND_DETAIL}))
    );

    let (status, body) = home
      .send(
        Method::POST,
        "/api/internal/web/draft/unread",
        Some(json!({"session_id": sid, "text": "   \n"})),
      )
      .await;
    assert_eq!(
      (status, body),
      (StatusCode::UNPROCESSABLE_ENTITY, json!({"detail": "draft body is empty"}))
    );

    let (status, body) = home
      .send(
        Method::POST,
        "/api/internal/web/cold-read-check",
        Some(json!({"session_id": sid, "name": "draft", "text": DRAFT, "backend": "probe", "findings": ["x"]})),
      )
      .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["detail"][0]["type"], json!("missing"));
    assert_eq!(body["detail"][0]["loc"], json!(["body", "answer"]));

    let (status, body) = home
      .send(
        Method::POST,
        "/api/internal/web/cold-read-check",
        Some(json!({
          "session_id": sid,
          "name": "draft",
          "text": DRAFT,
          "backend": "probe",
          "findings": ["x"],
          "answer": ANSWER,
          "item": {"text": "t", "context": "c"},
        })),
      )
      .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["detail"][0]["type"], json!("extra_forbidden"));
    assert_eq!(body["detail"][0]["loc"], json!(["body", "item"]));
  }
}
