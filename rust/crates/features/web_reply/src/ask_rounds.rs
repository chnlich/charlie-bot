//! The cold-read rounds of a Waiting on you item.
//!
//! An item needs a cold read until a read of its current text lists no codes on its `CODES:` line and names a kind on its
//! `KIND:` line. A read that lists codes, or that names no kind, holds the item, and the item is read again, text
//! unchanged or not. The third submission after two held reads stores the item, and the findings of those reads stay on
//! the record. Items are identified by their linked page, so an edited text does not restart the count, and the count
//! covers the reads since the user's last message.

use std::collections::HashSet;

use anyhow::Context;
use charliebot_core::event_types::{self, COLD_READ_CHECK, USER};
use charliebot_services::FeatureContext;
use charliebot_store::CompactValue;
use charliebot_tasks::{cold_read, cold_read_advice, cold_read_shorthand};
use serde_json::Value;

use crate::cold_read_record;
use crate::reply_history;
use crate::reply_shared::WebReplyError;
use crate::waiting_kind;

/// The item cold reads of one session, in the form the rounds read: the digests of every read that held nothing, and the
/// reads since the user's last message, oldest first.
pub(crate) struct AskLog {
  accepted: HashSet<String>,
  window: Vec<AskRead>,
}

/// One item read: the digest of the text it read, the item's link, and whether it holds the item: it listed codes, or
/// its answer names no kind.
pub(crate) struct AskRead {
  digest: String,
  link: Option<String>,
  held: bool,
}

/// The item cold reads of the session's events, which are in log order.
pub(crate) async fn log(features: &FeatureContext, session_id: &str) -> Result<AskLog, WebReplyError> {
  let events = reply_history::facts_of_types(features, session_id, &[COLD_READ_CHECK, USER]).await?;
  Ok(log_of(&events))
}

fn log_of(events: &[CompactValue]) -> AskLog {
  let mut accepted = HashSet::new();
  let mut window = Vec::new();
  for event in events {
    if event_types::is_real_user_message(event) {
      window.clear();
      continue;
    }
    if cold_read_record::cold_read_record_name(event) != Some(cold_read::ASK) {
      continue;
    }
    let Some(digest) = event.get(crate::reply_shared::ITEM_SHA256).and_then(CompactValue::as_str) else { continue };
    let listed_codes =
      event.get("findings").and_then(CompactValue::as_array).is_some_and(|findings| !findings.is_empty());
    let named_kind = event
      .get(waiting_kind::ANSWER_FIELD)
      .and_then(CompactValue::as_str)
      .and_then(waiting_kind::judged_kind)
      .is_some();
    let held = listed_codes || !named_kind;
    if !held {
      accepted.insert(digest.to_string());
    }
    window.push(AskRead {
      digest: digest.to_string(),
      link: event.get("link").and_then(CompactValue::as_str).map(str::to_string),
      held,
    });
  }
  AskLog { accepted, window }
}

/// The hold lines of an item's read: one for each code that its CODES line lists, other than the reader's known terms.
pub(crate) fn holds(item: &Value, answer: &str, known: &[String]) -> anyhow::Result<Vec<String>> {
  let text = item.get("text").and_then(Value::as_str).context("a waiting item has no text")?;
  Ok(
    cold_read_shorthand::unknown_codes_of(answer, known)?
      .iter()
      .map(|code| format!("FAIL Waiting on you ({text}): {}", cold_read_advice::finding_of(code)))
      .collect(),
  )
}

/// The findings an item read records: the finding of each code that an ask read's CODES line lists, other than the
/// reader's known terms. Other reads record none.
pub(crate) fn recorded_findings(name: &str, answer: &str, known: &[String]) -> anyhow::Result<Option<Vec<String>>> {
  if name != cold_read::ASK {
    return Ok(None);
  }
  let codes = cold_read_shorthand::unknown_codes_of(answer, known)?;
  Ok(Some(codes.iter().map(|code| cold_read_advice::finding_of(code)).collect()))
}

/// Whether the item with the digest `digest` and the link `link` needs a cold read now.
pub(crate) fn needs_read(log: &AskLog, digest: &str, link: Option<&str>) -> bool {
  let own: Vec<&AskRead> = log.window.iter().filter(|read| read.link.as_deref() == link).collect();
  let holds = own.iter().filter(|read| read.held).count();
  match holds {
    0 => !log.accepted.contains(digest),
    1 => !own.last().is_some_and(|read| !read.held && read.digest == digest),
    _ => false,
  }
}

#[cfg(test)]
mod tests {
  use serde_json::{Value, json};

  use super::*;

  /// An ask read that names a kind, so that only its codes decide whether it holds the item.
  fn read(digest: &str, link: &str, findings: &[&str]) -> CompactValue {
    CompactValue::from_value(&json!({
      "type": COLD_READ_CHECK,
      "name": cold_read::ASK,
      "item_sha256": digest,
      "link": link,
      "findings": findings,
      "answer": "Clear.\nKIND: takeoff",
    }))
  }

  /// An ask read that names no kind: it holds the item whatever its codes.
  fn unjudged_read(digest: &str, link: &str) -> CompactValue {
    CompactValue::from_value(&json!({
      "type": COLD_READ_CHECK,
      "name": cold_read::ASK,
      "item_sha256": digest,
      "link": link,
      "findings": [],
      "answer": "Clear.",
    }))
  }

  fn user() -> CompactValue {
    CompactValue::from_value(&json!({"type": USER, "content": "next"}))
  }

  /// A tool result, which the store keeps as a user event without top-level content.
  fn tool_result() -> CompactValue {
    CompactValue::from_value(&json!({
      "type": USER,
      "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t", "content": "ok"}]},
    }))
  }

  #[test]
  fn an_unread_item_needs_its_first_read() {
    assert!(needs_read(&log_of(&[]), "a", Some("file:///a.html")));
  }

  #[test]
  fn an_accepted_text_is_not_read_again() {
    let log = log_of(&[read("a", "file:///a.html", &[])]);

    assert!(!needs_read(&log, "a", Some("file:///a.html")));
  }

  #[test]
  fn a_listed_code_holds_the_item_and_it_is_read_again_unchanged() {
    let log = log_of(&[read("a", "file:///a.html", &["F12 stands without a gloss or a readable name"])]);

    assert!(needs_read(&log, "a", Some("file:///a.html")));
  }

  #[test]
  fn a_second_read_that_lists_no_codes_stores_the_item() {
    let log = log_of(&[
      read("a", "file:///a.html", &["F12 stands without a gloss or a readable name"]),
      read("a", "file:///a.html", &[]),
    ]);

    assert!(!needs_read(&log, "a", Some("file:///a.html")));
  }

  #[test]
  fn a_third_submission_stores_the_item_after_two_code_listing_reads() {
    let finding = "F12 stands without a gloss or a readable name";
    let log = log_of(&[read("a", "file:///a.html", &[finding]), read("a", "file:///a.html", &[finding])]);

    assert!(!needs_read(&log, "a", Some("file:///a.html")));
  }

  #[test]
  fn an_edited_text_of_the_same_page_keeps_its_count() {
    let finding = "F12 stands without a gloss or a readable name";
    let log = log_of(&[read("a", "file:///a.html", &[finding]), read("a", "file:///a.html", &[finding])]);

    assert!(!needs_read(&log, "b", Some("file:///a.html")));
  }

  #[tokio::test]
  async fn an_item_that_lists_a_code_is_read_twice_and_stored_at_the_third_submission() {
    use crate::status::{record_item_check, set_status, unread_waiting};
    use crate::test_support::Home;

    let home = Home::new();
    let sid = home.manager("session", None).await;
    let item = json!({
      "text": "Pick the option",
      "context": "Options: F12 or keep.",
      "link": home.decision_link(),
      "kind": "takeoff",
    });
    let body = json!({"waiting": [item]}).to_string();
    let held = "(1) Pick the option.\n(3) CODES: F12\nKIND: takeoff";

    for _ in 0..2 {
      let unread = unread_waiting(&home.features, &sid, &body).await.expect("the unread query");
      assert_eq!(unread["unread"].as_array().map(Vec::len), Some(1));
      record_item_check(&home.features, &sid, cold_read::ASK, &item, "synthetic-haiku", held)
        .await
        .expect("the held read records");
    }

    let unread = unread_waiting(&home.features, &sid, &body).await.expect("the third submission's query");
    assert_eq!(unread["unread"], json!([]));
    set_status(&home.features, &sid, &body).await.expect("the third submission stores the item");
    let checks: Vec<Value> = home.events(&sid).into_iter().filter(|event| event["name"] == cold_read::ASK).collect();
    assert_eq!(checks.len(), 2);
    assert_eq!(checks[1]["findings"], json!(["F12 stands without a gloss or a readable name"]));
  }

  #[test]
  fn an_unjudged_read_is_read_again_and_a_second_one_stops_the_rounds() {
    let once = log_of(&[unjudged_read("a", "file:///a.html")]);
    let twice = log_of(&[unjudged_read("a", "file:///a.html"), unjudged_read("a", "file:///a.html")]);

    assert!(needs_read(&once, "a", Some("file:///a.html")), "the first unjudged read asks for a re-read");
    assert!(!needs_read(&twice, "a", Some("file:///a.html")), "the second leaves the judgement to the status set");
  }

  #[test]
  fn a_judged_read_with_no_codes_accepts_the_text() {
    assert!(!needs_read(&log_of(&[read("a", "file:///a.html", &[])]), "a", Some("file:///a.html")));
  }

  #[test]
  fn a_user_message_restarts_the_count_but_keeps_an_accepted_text() {
    let finding = "F12 stands without a gloss or a readable name";
    let held = log_of(&[read("a", "file:///a.html", &[finding]), user()]);
    let accepted = log_of(&[read("b", "file:///b.html", &[]), user()]);

    assert!(needs_read(&held, "a", Some("file:///a.html")) && held.window.is_empty());
    assert!(!needs_read(&accepted, "b", Some("file:///b.html")));
  }

  #[test]
  fn a_tool_result_between_two_held_reads_keeps_the_count_at_the_limit() {
    let finding = "F12 stands without a gloss or a readable name";
    let log =
      log_of(&[read("a", "file:///a.html", &[finding]), tool_result(), read("a", "file:///a.html", &[finding])]);

    assert!(!needs_read(&log, "a", Some("file:///a.html")), "two held reads reach the limit across a tool result");
  }

  #[test]
  fn a_real_user_message_between_two_held_reads_clears_the_count() {
    let finding = "F12 stands without a gloss or a readable name";
    let log = log_of(&[read("a", "file:///a.html", &[finding]), user(), read("a", "file:///a.html", &[finding])]);

    assert!(needs_read(&log, "a", Some("file:///a.html")), "the user's message starts a new count");
  }
}
