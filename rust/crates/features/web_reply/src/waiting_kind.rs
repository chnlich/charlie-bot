//! The kind of each Waiting on you item. A status set stores an item only when its declared kind is one of the
//! user-only kinds that the Status Block of `prompts/master.md` lists, and when the item's cold read judges that same
//! kind. A session settles every other decision by its goal, so that decision never reaches the list.
//!
//! The cold read names the kind it judges on a `KIND:` line of its answer (`prompts/cold_read.md`, question 9). The
//! status set reads that judgement from the item's `ask` record and never trusts the declared kind alone.

use std::collections::HashMap;

use axum::http::StatusCode;
use charliebot_core::waiting_kind::{READ, REVIEW, TAKEOFF, USER_ACTION, USER_ONLY_KINDS};
use charliebot_store::ChatEvent;
use charliebot_store::compact::CompactValue;
use charliebot_tasks::{cold_read, cold_read_answer};

use crate::cold_read_record;
use crate::metadata::WaitingItem;
use crate::reply::WebReplyError;

/// The judgement of a decision that no user-only kind fits, such as a reversible wording or design choice.
pub(crate) const OTHER: &str = "other";

/// The kinds a cold read may judge: the user-only kinds and `other`.
const JUDGED_KINDS: [&str; 4] = [TAKEOFF, USER_ACTION, REVIEW, OTHER];
/// The label of the answer line that names the kind a cold read judged.
const KIND_LABEL: &str = "KIND:";
/// The record field that holds a cold read's answer.
pub(crate) const ANSWER_FIELD: &str = "answer";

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
       {USER_ACTION} (an action or a fact only the user has), {REVIEW} (the review of a product that affects other \
       people or cannot be undone), {READ} (a page or document the session handed the user to read). Decide \
       each other item by your Goal, or send it to your parent node with `charliebot session send`.",
      refusals.join("\n")
    ),
  ))
}

/// Whether the item is the `read` kind: a page or document the session handed the user to read. It skips every
/// decision judgement — the decision-page link rule, the kind cold read, the settle read and the optional-item
/// probe — and keeps the checks every item passes.
pub(crate) fn is_read(item: &WaitingItem) -> bool {
  item.kind.as_deref() == Some(READ)
}

/// Refuse a `read` item whose link is missing or names nothing the hand-over rule recognizes as a page or document:
/// a file-server page of any genre, a Feishu or Lark document, or a Google document.
pub(crate) fn refuse_bad_read_links(items: &[WaitingItem]) -> Result<(), WebReplyError> {
  let refusals: Vec<String> = items
    .iter()
    .enumerate()
    .filter(|(_, item)| is_read(item))
    .filter_map(|(index, item)| match item.link.as_deref() {
      None => Some(format!("- waiting.{index} {:?} has kind {READ:?} but no link", item.text)),
      Some(link) if !charliebot_store::handed_page::links_page(link) => Some(format!(
        "- waiting.{index} {:?} has kind {READ:?} but its link {link:?} is not a page or document the hand-over \
         rule recognizes",
        item.text
      )),
      Some(_) => None,
    })
    .collect();
  if refusals.is_empty() {
    return Ok(());
  }
  Err(WebReplyError::refused(
    StatusCode::UNPROCESSABLE_ENTITY,
    format!(
      "Status set refused; nothing was stored:\n{}\nA `{READ}` item links the page or document the session handed \
       the user: a file-server page, a Feishu or Lark document, or a Google document.",
      refusals.join("\n")
    ),
  ))
}

/// What a cold read of an item judged: a kind, or no kind when the answer names none.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Judgement {
  Kind(&'static str),
  NoKind,
}

/// The kind that a cold read's answer judges: the one kind its `KIND:` lines name. Lines that repeat the same kind judge
/// it. `None` for an answer with no such line, with a line that names no judged kind, or with lines that name different
/// kinds.
pub(crate) fn judged_kind(answer: &str) -> Option<&'static str> {
  let mut kinds = answer.lines().filter_map(kind_text).map(judged_kind_of_text);
  let kind = kinds.next()??;
  kinds.all(|other| other == Some(kind)).then_some(kind)
}

/// The characters that may follow a kind word and set off the reason after it: the em dash, the en dash, the hyphen and
/// the colon, in ASCII and full width.
const KIND_SEPARATORS: [char; 5] = ['—', '–', '-', ':', '：'];

/// The judged kind that a kind line's text names: `takeoff`, `user_action`, `review` or `other`, with the code ticks
/// around it. The kind word must end the text, or be followed by whitespace, a separator of `KIND_SEPARATORS`
/// or a code tick; the free text after it gives the reason and does not change the kind. `None` for any other text.
pub(crate) fn judged_kind_of_text(text: &str) -> Option<&'static str> {
  let text = text.trim().trim_start_matches('`');
  let word_end =
    text.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).unwrap_or(text.len());
  let (word, after) = text.split_at(word_end);
  let after = after.trim_start_matches('`');
  let ends_word = after.is_empty()
    || after.starts_with(|c: char| c.is_whitespace() || KIND_SEPARATORS.contains(&c));
  if !ends_word {
    return None;
  }
  JUDGED_KINDS.into_iter().find(|kind| *kind == word)
}

/// The text that a line gives after the `KIND:` label, for a line that starts with the label under any question number
/// (`cold_read_answer::strip_any_question_label`).
fn kind_text(line: &str) -> Option<&str> {
  let rest = cold_read_answer::strip_any_question_label(line);
  Some(rest.strip_prefix(KIND_LABEL)?.trim())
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

/// What the latest `ask` cold read of each item digest judged, read from the events of a session's cold-read checks.
/// The latest record of a digest wins, so a read that names no kind replaces an earlier judgement of the same text.
pub(crate) fn judged_kinds(events: &[ChatEvent], digest_field: &str) -> HashMap<String, Judgement> {
  let mut kinds = HashMap::new();
  for event in events {
    if cold_read_record::cold_read_record_name(event) != Some(cold_read::ASK) {
      continue;
    }
    let digest = event.get(digest_field).and_then(CompactValue::as_str);
    let answer = event.get(ANSWER_FIELD).and_then(CompactValue::as_str);
    if let (Some(digest), Some(answer)) = (digest, answer) {
      let judgement = judged_kind(answer).map_or(Judgement::NoKind, Judgement::Kind);
      kinds.insert(digest.to_string(), judgement);
    }
  }
  kinds
}

/// The refusal line of an item whose cold read judged a kind other than its declared kind, or judged a kind that is
/// not user-only, or named no kind at all once it has had its re-read. `None` when the cold read judged the declared kind
/// and that kind is user-only, when no cold read has judged the item, and when the item still needs its re-read.
pub(crate) fn judged_mismatch(
  index: usize,
  item: &WaitingItem,
  judgement: Option<Judgement>,
  needs_read: bool,
) -> Option<String> {
  let judgement = judgement?;
  let declared = item
    .kind
    .as_deref()
    .expect("a status set refuses an item without a kind before it checks the cold read");
  let judged = match judgement {
    Judgement::NoKind if needs_read => return None,
    Judgement::NoKind => {
      return Some(format!(
        "- waiting.{index} {:?} has kind {declared:?}, but its cold read named no kind after its re-read. Its cold read \
         must name one kind on a `KIND:` line, one of {}.",
        item.text,
        JUDGED_KINDS.join(", ")
      ));
    }
    Judgement::Kind(judged) => judged,
  };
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
    assert_eq!(judged_kind("KIND: other"), Some(OTHER));
    assert_eq!(judged_kind("KIND: other — reason"), Some(OTHER), "a reason after an em dash");
    assert_eq!(judged_kind("KIND: takeoff - reason"), Some(TAKEOFF), "a reason after a hyphen");
    assert_eq!(
      judged_kind("KIND: takeoff\n**(9)** KIND: takeoff"),
      Some(TAKEOFF),
      "a repeated line of the same kind"
    );
    assert_eq!(
      judged_kind("KIND: takeoff\n**(9)** KIND: takeoff — reason"),
      Some(TAKEOFF),
      "a repeated kind with a reason"
    );
    assert_eq!(
      judged_kind("The page is clear. No kind line here."),
      None,
      "an answer with no kind line"
    );
    assert_eq!(
      judged_kind("KIND: takeoff\nKIND: review"),
      None,
      "an answer whose kind lines name two kinds"
    );
    assert_eq!(
      judged_kind("KIND: other — reason\nKIND: takeoff"),
      None,
      "a reason does not join two kinds"
    );
    assert_eq!(judged_kind("KIND: wording_choice"), None, "a token outside the judged kinds");
    assert_eq!(
      judged_kind("KIND: banana — reason"),
      None,
      "a word outside the judged kinds, with a reason"
    );
    assert_eq!(
      judged_kind("KIND: others"),
      None,
      "a word that only starts with a kind is not that kind"
    );
    assert_eq!(
      judged_kind("KIND: takeoffs — reason"),
      None,
      "a longer word that starts with a kind"
    );
    assert_eq!(judged_kind("KIND: open_cause"), None, "open_cause is no longer a judged kind");
    assert_eq!(judged_kind("KIND: open_cause — reason"), None, "a removed kind with a reason");
  }

  #[test]
  fn every_judged_kind_takes_a_reason_after_each_separator() {
    for kind in JUDGED_KINDS {
      for separator in ["—", "–", "-", ":", "："] {
        let line = format!("9. KIND: {kind} {separator} the reason");
        assert_eq!(judged_kind(&line), Some(kind), "{line:?}");
      }
    }
  }

  #[test]
  fn each_captured_form_of_the_kind_line_judges_its_kind() {
    // Each form a cold read gives its kind line: the plain line, the line under a number label as `9.` and `(9)` put
    // it, under a bold number label as `**(9)**` puts it, and under the number of another question with the label in
    // backticks, as a live read of an English takeoff item put it.
    for line in [
      "KIND: takeoff",
      "9. KIND: takeoff",
      "(9) KIND: takeoff",
      "**(9)** KIND: takeoff",
      "8. `KIND: takeoff`",
    ] {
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
  fn a_record_without_a_kind_line_judges_no_kind_and_a_later_read_replaces_an_earlier_kind() {
    let legacy = json!({"type": "cold_read_check", "name": cold_read::ASK, "item_sha256": "d1", "answer": "Clear."});
    let judged = json!({
      "type": "cold_read_check", "name": cold_read::ASK, "item_sha256": "d2", "answer": "Clear.\nKIND: review",
    });
    let reread = json!({
      "type": "cold_read_check", "name": cold_read::ASK, "item_sha256": "d2", "answer": "Clear.",
    });
    let events: Vec<ChatEvent> =
      [legacy, judged, reread].iter().map(ChatEvent::from_value).collect();

    let kinds = judged_kinds(&events, "item_sha256");

    assert_eq!(kinds.get("d1"), Some(&Judgement::NoKind));
    assert_eq!(kinds.get("d2"), Some(&Judgement::NoKind), "the later read names no kind");
  }

  #[test]
  fn an_unjudged_item_is_refused_only_once_its_re_read_names_no_kind() {
    let item = WaitingItem {
      text: "Deploy the release".to_string(),
      context: None,
      link: None,
      kind: Some(TAKEOFF.to_string()),
      since: None,
      since_exact: None,
    };

    assert_eq!(judged_mismatch(0, &item, None, true), None, "never read");
    assert_eq!(
      judged_mismatch(0, &item, Some(Judgement::NoKind), true),
      None,
      "the re-read is the refusal"
    );
    let refusal =
      judged_mismatch(0, &item, Some(Judgement::NoKind), false).expect("the item is refused");
    assert!(refusal.contains("waiting.0") && refusal.contains("named no kind"), "{refusal}");
  }
}
