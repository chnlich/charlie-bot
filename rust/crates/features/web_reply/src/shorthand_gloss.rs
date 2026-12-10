//! The `shorthand-glossed` gate of a web reply and of a status set. Each command checks its text in the unread step,
//! before any cold read starts, so a refused text records no cold-read check. A goal, Now or Remaining text that the
//! stored status already holds is not judged, and a Waiting on you item carries the time it was first stored, so the
//! cutover passes the texts that predate the check.

use axum::http::StatusCode;
use charliebot_registry::FeatureContext;
use charliebot_registry::taste_hooks::ShorthandText;

use crate::metadata::WaitingItem;
use crate::reply_shared::WebReplyError;
use crate::status_patch::StatusPatch;
use crate::status_record::{WebStatus, effective_waiting};

/// Refuse a reply text that the check judges unglossed.
pub(crate) fn refuse_unglossed_reply(features: &FeatureContext, text: &str) -> Result<(), WebReplyError> {
  refuse(features, &[ShorthandText { text, stored_at: None }])
}

/// Refuse a status set whose texts the check judges unglossed. `stored` is the status the set would replace.
pub(crate) fn refuse_unglossed_status(
  features: &FeatureContext,
  patch: &StatusPatch,
  stored: Option<&WebStatus>,
) -> Result<(), WebReplyError> {
  refuse(features, &status_texts(patch, stored))
}

fn refuse(features: &FeatureContext, texts: &[ShorthandText<'_>]) -> Result<(), WebReplyError> {
  match features.refuse_unglossed(texts).map_err(WebReplyError::Failed)? {
    Some(reason) => Err(WebReplyError::refused(StatusCode::UNPROCESSABLE_ENTITY, reason)),
    None => Ok(()),
  }
}

/// The texts of a status set that the check judges, in the order the set names them: Goal, Now, each Waiting on you
/// item's text and context, then each Remaining step. A goal, Now or step that the stored status already holds passes:
/// it predates the check, or it was judged when it was stored.
fn status_texts<'a>(patch: &'a StatusPatch, stored: Option<&'a WebStatus>) -> Vec<ShorthandText<'a>> {
  let stored_waiting = stored.map(effective_waiting).unwrap_or_default();
  let held_goal = |text: &String| stored.is_some_and(|status| status.goal.as_ref() == Some(text));
  let held_now = |text: &String| stored.is_some_and(|status| status.now.as_ref() == Some(text));
  let held_step = |text: &String| stored.is_some_and(|status| status.remaining.contains(text));
  let mut texts = Vec::new();
  for goal in patch.goal.iter().flatten().filter(|goal| !held_goal(goal)) {
    texts.push(ShorthandText { text: goal.as_str(), stored_at: None });
  }
  for now in patch.now.iter().flatten().filter(|now| !held_now(now)) {
    texts.push(ShorthandText { text: now.as_str(), stored_at: None });
  }
  for item in patch.waiting.iter().flatten() {
    let stored_at = stored_waiting.iter().find(|old| same_item(old, item)).and_then(|old| old.since);
    texts.push(ShorthandText { text: item.text.as_str(), stored_at });
    if let Some(context) = &item.context {
      texts.push(ShorthandText { text: context.as_str(), stored_at });
    }
  }
  for step in patch.remaining.iter().flatten().filter(|step| !held_step(step)) {
    texts.push(ShorthandText { text: step.as_str(), stored_at: None });
  }
  texts
}

/// Whether a stored Waiting on you item is the same item as a submitted one: the same text and context.
fn same_item(stored: &WaitingItem, submitted: &WaitingItem) -> bool {
  stored.text == submitted.text && stored.context == submitted.context
}
