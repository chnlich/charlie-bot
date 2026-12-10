//! The cold-read rounds of a Waiting on you item.
//!
//! An item needs a cold read until a read of its current text lists no codes on its `CODES:` line. A read that lists
//! codes holds the item, and the item is read again, text unchanged or not. The third submission after two code-listing
//! reads stores the item, and the findings of those reads stay on the record. Items are identified by their linked page,
//! so an edited text does not restart the count, and the count covers the reads since the user's last message.

use std::collections::HashSet;

use anyhow::Context;
use charliebot_agents::cli_host::CliHost;
use charliebot_core::event_types::{COLD_READ_CHECK, USER};
use charliebot_registry::FeatureContext;
use charliebot_store::CompactValue;
use charliebot_tasks::{cold_read, cold_read_shorthand};
use serde_json::Value;

use crate::cold_read_record;
use crate::reply_history;
use crate::reply_shared::WebReplyError;

/// The item cold reads of one session, in the form the rounds read: the digests of every read that listed no codes,
/// and the reads since the user's last message, oldest first.
pub(crate) struct AskLog {
  accepted: HashSet<String>,
  window: Vec<AskRead>,
}

/// One item read: the digest of the text it read, the item's link, and whether it listed codes.
pub(crate) struct AskRead {
  digest: String,
  link: Option<String>,
  listed_codes: bool,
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
    if event.get("type").and_then(CompactValue::as_str) == Some(USER) {
      window.clear();
      continue;
    }
    if cold_read_record::cold_read_record_name(event) != Some(cold_read::ASK) {
      continue;
    }
    let Some(digest) = event.get(crate::reply_shared::ITEM_SHA256).and_then(CompactValue::as_str) else { continue };
    let listed_codes =
      event.get("findings").and_then(CompactValue::as_array).is_some_and(|findings| !findings.is_empty());
    if !listed_codes {
      accepted.insert(digest.to_string());
    }
    window.push(AskRead {
      digest: digest.to_string(),
      link: event.get("link").and_then(CompactValue::as_str).map(str::to_string),
      listed_codes,
    });
  }
  AskLog { accepted, window }
}

/// The SHORTHAND RULE block of an item's read: the item's text and context name the library ids the code judged.
pub(crate) fn item_rule(host: &CliHost, item: &Value) -> anyhow::Result<String> {
  let text = item.get("text").and_then(Value::as_str).context("a waiting item has no text")?;
  let texts: Vec<&str> = [Some(text), item.get("context").and_then(Value::as_str)].into_iter().flatten().collect();
  let checked = cold_read_shorthand::checked_ids(&host.registry, &host.cfg.charliebot_home, &texts)?;
  cold_read_shorthand::rule_block(&host.repo_root, &checked)
}

/// The hold lines of an item's read: one for each code that its CODES line lists.
pub(crate) fn holds(item: &Value, answer: &str) -> anyhow::Result<Vec<String>> {
  let text = item.get("text").and_then(Value::as_str).context("a waiting item has no text")?;
  Ok(
    cold_read_shorthand::codes_of(answer)?
      .iter()
      .map(|code| format!("FAIL Waiting on you ({text}): {}", cold_read_shorthand::finding_of(code)))
      .collect(),
  )
}

/// The findings an item read records: the finding of each code that an ask read's CODES line lists. Other reads record
/// none.
pub(crate) fn recorded_findings(name: &str, answer: &str) -> anyhow::Result<Option<Vec<String>>> {
  if name != cold_read::ASK {
    return Ok(None);
  }
  Ok(Some(cold_read_shorthand::codes_of(answer)?.iter().map(|code| cold_read_shorthand::finding_of(code)).collect()))
}

/// Whether the item with the digest `digest` and the link `link` needs a cold read now.
pub(crate) fn needs_read(log: &AskLog, digest: &str, link: Option<&str>) -> bool {
  let own: Vec<&AskRead> = log.window.iter().filter(|read| read.link.as_deref() == link).collect();
  let holds = own.iter().filter(|read| read.listed_codes).count();
  match holds {
    0 => !log.accepted.contains(digest),
    1 => !own.last().is_some_and(|read| !read.listed_codes && read.digest == digest),
    _ => false,
  }
}

#[cfg(test)]
mod tests {
  use serde_json::{Value, json};

  use super::*;

  fn read(digest: &str, link: &str, findings: &[&str]) -> CompactValue {
    CompactValue::from_value(&json!({
      "type": COLD_READ_CHECK,
      "name": cold_read::ASK,
      "item_sha256": digest,
      "link": link,
      "findings": findings,
    }))
  }

  fn user() -> CompactValue {
    CompactValue::from_value(&json!({"type": USER, "content": "next"}))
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
  fn a_user_message_restarts_the_count_but_keeps_an_accepted_text() {
    let finding = "F12 stands without a gloss or a readable name";
    let held = log_of(&[read("a", "file:///a.html", &[finding]), user()]);
    let accepted = log_of(&[read("b", "file:///b.html", &[]), user()]);

    assert!(needs_read(&held, "a", Some("file:///a.html")) && held.window.is_empty());
    assert!(!needs_read(&accepted, "b", Some("file:///b.html")));
  }
}
