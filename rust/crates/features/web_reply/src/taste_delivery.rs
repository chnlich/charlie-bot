//! The taste gate of a web reply: a reply that links a page of its session with an unchecked choice precedent is
//! refused before anything is recorded. The judgment lives in `features/taste`; this module makes the call and maps its
//! refusal to the reply's HTTP status.

use std::path::Path;

use axum::http::StatusCode;
use charliebot_registry::FeatureContext;

use crate::reply::WebReplyError;

/// Refuses `text` when a page it links fails the taste gate of `session_id`.
pub fn refuse_unchecked_taste(
  features: &FeatureContext,
  home: &Path,
  session_id: &str,
  text: &str,
) -> Result<(), WebReplyError> {
  let reason = features.registry.taste_hooks()?.check_delivery_text(
    &features.registry,
    Some(features.store.as_ref()),
    home,
    session_id,
    text,
  )?;
  match reason {
    Some(reason) => Err(WebReplyError::refused(StatusCode::UNPROCESSABLE_ENTITY, reason)),
    None => Ok(()),
  }
}

#[cfg(test)]
mod tests {
  use charliebot_core::event_types::WEB_REPLY;

  use super::*;
  use crate::reply::post_web_reply;
  use crate::test_support::{Home, TASTE_REFUSAL};

  #[tokio::test]
  async fn a_web_reply_the_taste_gate_refuses_is_not_recorded() {
    let home = Home::new();
    let sid = home.manager("session", None).await;

    let refusal = post_web_reply(&home.features, &sid, &format!("the answer {TASTE_REFUSAL}"), None)
      .await
      .expect_err("the taste gate refuses the reply");

    assert!(matches!(refusal, WebReplyError::Refused { status: StatusCode::UNPROCESSABLE_ENTITY, .. }));
    assert!(home.events(&sid).iter().all(|event| event["type"] != WEB_REPLY));
  }
}
