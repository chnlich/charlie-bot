//! The page-answer close at the admission of a task input: a complete page answer closes the session's takeoff items
//! that link the page. The rule is `features/web_reply`'s, reached through the registry's `PageAnswerClose` hook. No
//! failure here rejects the message.

use charliebot_core::event_types;
use charliebot_services::FeatureContext;
use charliebot_services::hooks::PageAnswerClose;
use serde_json::Value;

/// The items one admitted input closes, with the hook that found them; `None` when it closes none.
pub(super) struct ClosedItems(Option<(PageAnswerClose, Vec<String>)>);

/// The items `content` closes. Only a user message reads anything. The caller runs this before the control lock, and
/// the page read stays off the async worker. A failed check closes nothing.
pub(super) async fn check(
  features: &FeatureContext,
  session_id: &str,
  event_type: &str,
  content: &str,
) -> ClosedItems {
  let close = (event_type == event_types::USER).then(|| features.hooks.page_answer_close());
  let Some(close) = close.flatten() else {
    return ClosedItems(None);
  };
  match (close.answered_items)(features, session_id, content).await {
    Ok(ids) => ClosedItems((!ids.is_empty()).then_some((close, ids))),
    Err(error) => {
      tracing::warn!(
        session_id,
        error = %format!("{error:#}"),
        "page answer check failed; no item closes"
      );
      ClosedItems(None)
    }
  }
}

impl ClosedItems {
  /// Add the closed ids to the input event's payload; the task fold turns each into an Answer click record.
  pub(super) fn stamp(&self, payload: &mut Vec<(String, Value)>) {
    if let Some((_, ids)) = &self.0 {
      let ids = ids.iter().map(|id| Value::String(id.clone())).collect();
      payload.push((event_types::ANSWERED_ITEMS.to_string(), Value::Array(ids)));
    }
  }

  /// Tell the session's status pages, its own included, to read the status again. The caller runs this after the
  /// event is stored.
  pub(super) async fn notify(&self, features: &FeatureContext, session_id: &str) {
    if let Some((close, _)) = &self.0
      && let Err(error) = (close.notify_answered)(features, session_id).await
    {
      tracing::warn!(session_id, error = %format!("{error:#}"), "page answer notice failed");
    }
  }
}
