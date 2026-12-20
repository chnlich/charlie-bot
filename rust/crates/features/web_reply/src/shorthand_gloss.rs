//! The `shorthand-glossed` gate of a web reply and of a status set. A reply's unglossed ids are wording findings: they
//! hold the reply and count as one of its submissions (`reply_holds`). A status set refuses on them before it writes.
//! A goal, Now, Remaining step or Waiting on you item that the stored status already holds unchanged is not checked: the
//! stored status was either checked when it was written or written before the check existed, and an unchanged text says
//! nothing new. An edited text is checked. This needs no cutover instant: the comparison is with the stored text,
//! whatever time it was written.

use axum::http::StatusCode;
use charliebot_services::FeatureContext;
use charliebot_tasks::cold_read_advice;

use crate::metadata::WaitingItem;
use crate::reply_shared::WebReplyError;
use crate::status_patch::StatusPatch;
use crate::status_record::WebStatus;

/// The `shorthand-glossed` findings of a reply text, empty when it passes.
pub(crate) fn reply_findings(
  features: &FeatureContext,
  text: &str,
) -> Result<Vec<String>, WebReplyError> {
  features.unglossed_findings(&[text]).map_err(WebReplyError::Failed)
}

/// Refuse a status set whose texts the check judges unglossed. `stored` is the status the set would replace.
pub(crate) fn refuse_unglossed_status(
  features: &FeatureContext,
  patch: &StatusPatch,
  stored: Option<&WebStatus>,
) -> Result<(), WebReplyError> {
  refuse(features, &status_texts(patch, stored))
}

fn refuse(features: &FeatureContext, texts: &[&str]) -> Result<(), WebReplyError> {
  let findings = features.unglossed_findings(texts).map_err(WebReplyError::Failed)?;
  match cold_read_advice::refusal_of(&findings) {
    Some(reason) => Err(WebReplyError::refused(StatusCode::UNPROCESSABLE_ENTITY, reason)),
    None => Ok(()),
  }
}

/// The texts of a status set that the check judges, in the order the set names them: Goal, Now, each Waiting on you
/// item's text and context, then each Remaining step. A goal, Now or step that the stored status holds passes, and so
/// does a Waiting on you item that the stored status holds with the same text and context.
fn status_texts<'a>(patch: &'a StatusPatch, stored: Option<&'a WebStatus>) -> Vec<&'a str> {
  let stored_waiting: &[WaitingItem] = stored.map_or(&[], |status| status.waiting.as_slice());
  let held_goal = |text: &String| stored.is_some_and(|status| status.goal.as_ref() == Some(text));
  let held_now = |text: &String| stored.is_some_and(|status| status.now.as_ref() == Some(text));
  let held_step = |text: &String| stored.is_some_and(|status| status.remaining.contains(text));
  let mut texts = Vec::new();
  for goal in patch.goal.iter().flatten().filter(|goal| !held_goal(goal)) {
    texts.push(goal.as_str());
  }
  for now in patch.now.iter().flatten().filter(|now| !held_now(now)) {
    texts.push(now.as_str());
  }
  for item in patch.waiting.iter().flatten() {
    if stored_waiting.iter().any(|old| same_item(old, item)) {
      continue;
    }
    texts.push(item.text.as_str());
    if let Some(context) = &item.context {
      texts.push(context.as_str());
    }
  }
  for step in patch.remaining.iter().flatten().filter(|step| !held_step(step)) {
    texts.push(step.as_str());
  }
  texts
}

/// Whether a stored Waiting on you item is the same item as a submitted one: the same text and context.
fn same_item(stored: &WaitingItem, submitted: &WaitingItem) -> bool {
  stored.text == submitted.text && stored.context == submitted.context
}
