//! The kind of each Waiting on you item. A status set stores an item only when its declared kind is one of the
//! user-only kinds that the Status Block of `prompts/master.md` lists, and when the item's cold read judges that same
//! kind. A session settles every other decision by its goal, so that decision never reaches the list.
//!
//! The cold read names the kind it judges on a `KIND:` line of its answer (`prompts/cold_read.md`, question 9). The
//! status set reads that judgement from the item's `ask` record and never trusts the declared kind alone.

use std::collections::HashMap;

use axum::http::StatusCode;
use charliebot_store::ChatEvent;
use charliebot_store::compact::CompactValue;
use charliebot_tasks::cold_read;
use charliebot_tasks::cold_read_answer;

use crate::cold_read_record;
use crate::metadata::WaitingItem;
use crate::reply::WebReplyError;

/// The take off of a high-consequence step, or an explicit user approval that a rule requires.
pub(crate) const TAKEOFF: &str = "takeoff";
/// An action or a fact that only the user has.
pub(crate) const USER_ACTION: &str = "user_action";
/// The review of a delivered product.
pub(crate) const REVIEW: &str = "review";
/// Whether to pursue an open cause that an investigation stopped at.
pub(crate) const OPEN_CAUSE: &str = "open_cause";
/// The judgement of a decision that no user-only kind fits, such as a reversible wording or design choice.
const OTHER: &str = "other";

/// The user-only kinds, in the order the Status Block lists them.
const USER_ONLY_KINDS: [&str; 4] = [TAKEOFF, USER_ACTION, REVIEW, OPEN_CAUSE];
/// The kinds a cold read may judge: the user-only kinds and `other`.
const JUDGED_KINDS: [&str; 5] = [TAKEOFF, USER_ACTION, REVIEW, OPEN_CAUSE, OTHER];
/// The label of the answer line that names the kind a cold read judged.
const KIND_LABEL: &str = "KIND:";
/// The number of the question that asks for the kind: question (9) of the ask section in `prompts/cold_read.md`.
const KIND_QUESTION: usize = 9;
/// The record field that holds a cold read's answer.
const ANSWER_FIELD: &str = "answer";

/// Refuse a Waiting on you list that holds an item of no kind or of a kind that is not user-only. The refusal names
/// each such item with the kind it found, the user-only kinds, and the two ways to settle the other items.
pub(crate) fn refuse_non_user_only(items: &[WaitingItem]) -> Result<(), WebReplyError> {
  let refusals: Vec<String> = items
    .iter()
    .enumerate()
    .filter(|(_, item)| !item.kind.as_deref().is_some_and(|kind| USER_ONLY_KINDS.contains(&kind)))
    .map(|(index, item)| match &item.kind {
      Some(kind) => format!("- waiting.{index} {:?} has kind {kind:?}", item.text),
      None => format!("- waiting.{index} {:?} has no kind", item.text),
    })
    .collect();
  if refusals.is_empty() {
    return Ok(());
  }
  Err(WebReplyError::refused(
    StatusCode::UNPROCESSABLE_ENTITY,
    format!(
      "Status set refused; nothing was stored:\n{}\nEach Waiting on you item must have one of these kinds: \
       {TAKEOFF} (the take off of a high-consequence step, or an explicit user approval that a rule requires), \
       {USER_ACTION} (an action or a fact only the user has), {REVIEW} (the review of a delivered product), \
       {OPEN_CAUSE} (whether to pursue an open cause). Decide each other item by your Goal, or send it to your parent \
       node with `charliebot session send`.",
      refusals.join("\n")
    ),
  ))
}

/// The kind that a cold read's answer judges: the one token its `KIND:` lines name, when that token is a judged kind.
/// Lines that repeat the same kind judge it. `None` for an answer with no such line, with a token outside the judged
/// kinds, or with lines that name different kinds.
fn judged_kind(answer: &str) -> Option<&'static str> {
  let mut tokens = answer.lines().filter_map(kind_token);
  let token = tokens.next()?;
  if tokens.any(|other| other != token) {
    return None;
  }
  JUDGED_KINDS.into_iter().find(|kind| *kind == token)
}

/// The token that a line names after the `KIND:` label, for a line that starts with the label. The label may follow the
/// number of question (9), as in the captured answers `9. KIND: takeoff` and `**(9)** KIND: takeoff`.
fn kind_token(line: &str) -> Option<&str> {
  let rest = cold_read_answer::strip_question_label(line, KIND_QUESTION).unwrap_or(line.trim());
  Some(rest.strip_prefix(KIND_LABEL)?.trim().trim_matches('`'))
}

/// Refuse a cold-read answer that names no single judged kind, so that no record is stored without a judgement. The
/// refusal carries the rejected answer, so each refusal shows the form it came in.
pub(crate) fn require_judged_kind(answer: &str) -> Result<(), WebReplyError> {
  match judged_kind(answer) {
    Some(_) => Ok(()),
    None => Err(WebReplyError::refused(
      StatusCode::UNPROCESSABLE_ENTITY,
      format!(
        "the cold-read answer names no single kind: it needs one line `{KIND_LABEL} <kind>`, with <kind> one of {}; \
         the rejected answer:\n{answer}",
        JUDGED_KINDS.join(", ")
      ),
    )),
  }
}

/// The judged kind of each item digest that an `ask` record names, read from the events of a session's cold-read
/// checks. The latest record of a digest wins. A record whose answer names no kind is absent, so its item needs a read.
pub(crate) fn judged_kinds(events: &[ChatEvent], digest_field: &str) -> HashMap<String, &'static str> {
  let mut kinds = HashMap::new();
  for event in events {
    if cold_read_record::cold_read_record_name(event) != Some(cold_read::ASK) {
      continue;
    }
    let digest = event.get(digest_field).and_then(CompactValue::as_str);
    let judged = event.get(ANSWER_FIELD).and_then(CompactValue::as_str).and_then(judged_kind);
    if let (Some(digest), Some(judged)) = (digest, judged) {
      kinds.insert(digest.to_string(), judged);
    }
  }
  kinds
}

/// The refusal line of an item whose cold read judged a kind other than its declared kind, or judged a kind that is
/// not user-only. `None` when the cold read judged the declared kind and that kind is user-only, and when no cold read
/// has judged the item.
pub(crate) fn judged_mismatch(index: usize, item: &WaitingItem, judged: Option<&str>) -> Option<String> {
  let judged = judged?;
  let declared =
    item.kind.as_deref().expect("a status set refuses an item without a kind before it checks the cold read");
  if declared == judged && USER_ONLY_KINDS.contains(&judged) {
    return None;
  }
  Some(format!(
    "- waiting.{index} {:?} has kind {declared:?}, but its cold read judged it {judged:?}. Waiting on you holds only \
     the user-only kinds {}; decide it by your Goal, or send it to your parent node with `charliebot session send`.",
    item.text,
    USER_ONLY_KINDS.join(", ")
  ))
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::*;

  #[test]
  fn a_judged_kind_is_the_kind_that_the_kind_lines_name() {
    assert_eq!(judged_kind("Options are deploy or wait.\nKIND: takeoff"), Some(TAKEOFF));
    assert_eq!(judged_kind("KIND: `other`"), Some(OTHER));
    assert_eq!(judged_kind("KIND: takeoff\n**(9)** KIND: takeoff"), Some(TAKEOFF), "a repeated line of the same kind");
    assert_eq!(judged_kind("The page is clear. No kind line here."), None, "an answer with no kind line");
    assert_eq!(judged_kind("KIND: takeoff\nKIND: review"), None, "an answer whose kind lines name two kinds");
    assert_eq!(judged_kind("KIND: wording_choice"), None, "a token outside the judged kinds");
  }

  #[test]
  fn each_captured_form_of_the_kind_line_judges_its_kind() {
    // The kind line of each captured cold read of a Chinese takeoff item: the plain line, and the line under a number
    // label, as `9.` and `(9)` put it, and under a bold number label, as `**(9)**` puts it.
    for line in ["KIND: takeoff", "9. KIND: takeoff", "(9) KIND: takeoff", "**(9)** KIND: takeoff"] {
      let answer = format!("8. NOT STATED: 回滚方案。\n{line}");

      assert_eq!(judged_kind(&answer), Some(TAKEOFF), "{line:?}");
    }
  }

  #[test]
  fn a_refusal_names_no_kind_or_two_kinds_and_carries_the_rejected_answer() {
    for answer in [
      "8. NOT STATED: 回滚方案。\n9. 决定是上线。",
      "9. KIND: takeoff\n9. KIND: review",
      "KIND: takeoff\n**(9)** KIND: user_action",
    ] {
      let Err(WebReplyError::Refused { detail, .. }) = require_judged_kind(answer) else {
        panic!("the answer {answer:?} is accepted");
      };

      assert!(detail.contains(answer), "{detail}");
    }
  }

  #[test]
  fn a_legacy_record_without_a_kind_line_is_not_a_judgement() {
    let legacy = json!({"type": "cold_read_check", "name": cold_read::ASK, "item_sha256": "d1", "answer": "Clear."});
    let judged = json!({
      "type": "cold_read_check", "name": cold_read::ASK, "item_sha256": "d2", "answer": "Clear.\nKIND: review",
    });
    let events: Vec<ChatEvent> = [legacy, judged].iter().map(ChatEvent::from_value).collect();

    let kinds = judged_kinds(&events, "item_sha256");

    assert_eq!(kinds.get("d1"), None);
    assert_eq!(kinds.get("d2"), Some(&REVIEW));
  }
}
