//! The cold-read rounds of a Waiting on you item and of the Now line.
//!
//! An item needs a cold read until a read of its current text lists no codes on its `CODES:` line and names a kind on its
//! `KIND:` line. A read that lists codes, or that names no kind, holds the item, and the item is read again, text
//! unchanged or not. The third submission after two held reads stores the item, and the findings of those reads stay on
//! the record. Items are identified by their linked page, so an edited text does not restart the count, and the count
//! covers the reads since the user's last message.
//!
//! A read whose `HOW:` line says `missing` holds the item too, and that hold has no cap: the item is read at each
//! submission until a read of its own text says `shown` or `no change` on that line. A read past the cap of the other
//! findings holds only by that line.
//!
//! The Now line shares the window. A read of the Now holds it when its findings list anything, and two held reads
//! store the set, which then lists the findings (`now_rounds`). A claim refusal is not a finding, so it holds nothing
//! here. Each submission counts as one read, replayed or fresh. A stored Now starts the Now count again, as a user
//! message does, and leaves the item count as it was. A submission whose Now text the window already read replays that
//! read's answer, so the same text gets the same verdict.

use std::collections::HashSet;

use anyhow::Context;
use charliebot_core::event_types::{self, COLD_READ_CHECK, USER, WEB_STATUS, WEB_STATUS_CHANGED};
use charliebot_services::FeatureContext;
use charliebot_store::CompactValue;
use charliebot_tasks::{cold_read, cold_read_advice, cold_read_glossed_run, cold_read_shorthand};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::cold_read_record;
use crate::how_line::{self, How};
use crate::reply_history;
use crate::reply_shared::WebReplyError;
use crate::status_record::{NOW_FIELD, NOW_SHA256};
use crate::waiting_kind;

/// The cold reads of one session, in the form the rounds read: the digests of every item read that held nothing, and the
/// reads since the user's last message, oldest first.
pub(crate) struct AskLog {
  accepted: HashSet<String>,
  window: Vec<AskRead>,
}

/// What one read judged: the Waiting on you item of a link, the opening of the page a link names, or the Now line.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Subject {
  Item(Option<String>),
  Opening(Option<String>),
  Now,
}

/// The answer and backend of a Now read, which a submission of the same Now text replays.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct Replay {
  pub(crate) answer: String,
  pub(crate) backend: String,
}

/// The Now round of one submission: the held Now reads since the user's last message or the stored Now, and the replay of
/// the latest read of the submitted Now text in that window, when there is one.
#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct NowRound {
  pub(crate) held_reads: usize,
  pub(crate) replay: Option<Replay>,
}

/// One read: the digest of the text it read, what it judged, and whether it holds: an item read listed codes or names
/// no kind, and a Now read has findings. An item read also keeps whether its `HOW:` line says `missing`, `None` for an
/// answer without the line. A Now read keeps the answer it gave, for a replay.
pub(crate) struct AskRead {
  digest: String,
  subject: Subject,
  held: bool,
  how_missing: Option<bool>,
  replay: Option<Replay>,
}

impl AskRead {
  fn is_item_of(&self, link: Option<&str>) -> bool {
    matches!(&self.subject, Subject::Item(own) if own.as_deref() == link)
  }

  fn is_now(&self) -> bool {
    self.subject == Subject::Now
  }

  fn is_opening_of(&self, link: Option<&str>) -> bool {
    matches!(&self.subject, Subject::Opening(own) if own.as_deref() == link)
  }
}

/// The cold reads of the session's events, which are in log order.
pub(crate) async fn log(
  features: &FeatureContext,
  session_id: &str,
) -> Result<AskLog, WebReplyError> {
  // The user type also carries tool output, which `log_of` reads nothing from.
  let types = [COLD_READ_CHECK, USER, WEB_STATUS];
  let events = reply_history::facts_matching(features, session_id, &types, |event| {
    event.get("type").and_then(CompactValue::as_str) != Some(USER)
      || event_types::is_real_user_message(event)
  })
  .await?;
  Ok(log_of(&events))
}

fn log_of(events: &[CompactValue]) -> AskLog {
  let mut accepted = HashSet::new();
  let mut window: Vec<AskRead> = Vec::new();
  for event in events {
    if event_types::is_real_user_message(event) {
      window.clear();
      continue;
    }
    if is_stored_now(event) {
      window.retain(|read| !read.is_now());
      continue;
    }
    match cold_read_record::cold_read_record_name(event) {
      Some(cold_read::NOW) => {
        if let Some(read) = now_read_of(event) {
          window.push(read);
        }
      }
      Some(cold_read::ASK) => {
        let Some(digest) =
          event.get(crate::reply_shared::ITEM_SHA256).and_then(CompactValue::as_str)
        else {
          continue;
        };
        let listed_codes = event
          .get("findings")
          .and_then(CompactValue::as_array)
          .is_some_and(|findings| !findings.is_empty());
        let answer = event.get(waiting_kind::ANSWER_FIELD).and_then(CompactValue::as_str);
        let named_kind = answer.and_then(waiting_kind::judged_kind).is_some();
        let held = listed_codes || !named_kind;
        let how_missing =
          answer.and_then(how_line::how_of).map(|how| matches!(how, How::Missing(_)));
        if !held && how_missing != Some(true) {
          accepted.insert(digest.to_string());
        }
        window.push(AskRead {
          digest: digest.to_string(),
          subject: Subject::Item(
            event.get("link").and_then(CompactValue::as_str).map(str::to_string),
          ),
          held,
          how_missing,
          replay: None,
        });
      }
      Some(cold_read::OPENING) => {
        let Some(digest) =
          event.get(crate::reply_shared::ITEM_SHA256).and_then(CompactValue::as_str)
        else {
          continue;
        };
        let held = event
          .get("findings")
          .and_then(CompactValue::as_array)
          .is_some_and(|findings| !findings.is_empty());
        window.push(AskRead {
          digest: digest.to_string(),
          subject: Subject::Opening(
            event.get("link").and_then(CompactValue::as_str).map(str::to_string),
          ),
          held,
          how_missing: None,
          replay: None,
        });
      }
      _ => {}
    }
  }
  AskLog { accepted, window }
}

/// The window read of one Now record: its digest, whether it holds the Now, and the answer that a replay gives. A record
/// with no digest is not a read of the Now text.
fn now_read_of(event: &CompactValue) -> Option<AskRead> {
  let digest = event.get(NOW_SHA256).and_then(CompactValue::as_str)?;
  let listed = event
    .get("findings")
    .and_then(CompactValue::as_array)
    .is_some_and(|findings| !findings.is_empty());
  let answer = event.get("answer").and_then(CompactValue::as_str);
  let backend = event.get("backend").and_then(CompactValue::as_str);
  Some(AskRead {
    digest: digest.to_string(),
    subject: Subject::Now,
    held: listed,
    how_missing: None,
    replay: answer
      .zip(backend)
      .map(|(answer, backend)| Replay { answer: answer.to_string(), backend: backend.to_string() }),
  })
}

/// Whether the event is a stored status that changed the Now.
fn is_stored_now(event: &CompactValue) -> bool {
  event.get("type").and_then(CompactValue::as_str) == Some(WEB_STATUS)
    && event
      .get(WEB_STATUS_CHANGED)
      .and_then(CompactValue::as_array)
      .is_some_and(|changed| changed.iter().any(|name| name.as_str() == Some(NOW_FIELD)))
}

/// The Now round of the submission whose Now text has the digest `digest`.
pub(crate) fn now_round(log: &AskLog, digest: &str) -> NowRound {
  NowRound {
    held_reads: log.window.iter().filter(|read| read.is_now() && read.held).count(),
    replay: log
      .window
      .iter()
      .rev()
      .find(|read| read.is_now() && read.digest == digest)
      .and_then(|read| read.replay.clone()),
  }
}

/// The held opening reads of the window for the page `link` names: the count that caps the opening check's holds.
pub(crate) fn opening_held(log: &AskLog, link: Option<&str>) -> usize {
  log.window.iter().filter(|read| read.is_opening_of(link) && read.held).count()
}

/// The texts that explain an item's terms: its text, and its context when the item has one.
fn item_texts(item: &Value) -> anyhow::Result<Vec<&str>> {
  let text = item.get("text").and_then(Value::as_str).context("a waiting item has no text")?;
  let mut texts = vec![text];
  if let Some(context) = item.get("context").filter(|context| !context.is_null()) {
    texts.push(context.as_str().context("a waiting item's context is not text")?);
  }
  Ok(texts)
}

/// The codes of an ask read that the item does not explain: the codes that `unknown_codes_of`
/// keeps, less those that a glossed run of the item's texts ends with (`cold_read_glossed_run`).
fn unexplained_codes(item: &Value, answer: &str, known: &[String]) -> anyhow::Result<Vec<String>> {
  let texts = item_texts(item)?;
  Ok(
    cold_read_shorthand::unknown_codes_of(answer, known)?
      .into_iter()
      .filter(|code| !cold_read_glossed_run::ends_a_glossed_run(code, &texts))
      .collect(),
  )
}

/// The hold lines of an item's read: one for each unexplained code that its CODES line lists, unless `codes_capped`
/// says the item's code holds are spent, then one for a `HOW: missing` line. An answer without a readable `CODES:` or
/// `HOW:` line is a reader fault.
pub(crate) fn holds(
  item: &Value,
  answer: &str,
  known: &[String],
  codes_capped: bool,
) -> anyhow::Result<Vec<String>> {
  let text = item.get("text").and_then(Value::as_str).context("a waiting item has no text")?;
  let codes = unexplained_codes(item, answer, known)?;
  let how = how_line::how_of(answer).with_context(|| {
    format!("the cold-read answer has no readable `HOW:` line; the answer:\n{answer}")
  })?;
  let mut lines: Vec<String> = codes
    .iter()
    .filter(|_| !codes_capped)
    .map(|code| format!("FAIL Waiting on you ({text}): {}", cold_read_advice::finding_of(code)))
    .collect();
  if let How::Missing(parts) = how {
    lines.push(format!(
      "FAIL Waiting on you ({text}): the linked page does not say how the change works, missing {}. Write it as page \
       text open on the linked page, before the options: NOW what happens today, AFTER what happens with the change, \
       WHY that gives the result, EXAMPLE one case followed through both.",
      parts.join(", ")
    ));
  }
  Ok(lines)
}

/// The findings an item read records: the finding of each unexplained code that an ask read's
/// CODES line lists. Other reads record none.
pub(crate) fn recorded_findings(
  name: &str,
  item: &Value,
  answer: &str,
  known: &[String],
) -> anyhow::Result<Option<Vec<String>>> {
  if name != cold_read::ASK {
    return Ok(None);
  }
  let codes = unexplained_codes(item, answer, known)?;
  Ok(Some(codes.iter().map(|code| cold_read_advice::finding_of(code)).collect()))
}

/// The held code and kind reads of the window for the item of `link`.
fn item_held(log: &AskLog, link: Option<&str>) -> usize {
  log.window.iter().filter(|read| read.is_item_of(link) && read.held).count()
}

/// Whether the item of `link` has had its two held code and kind reads, so a further read holds nothing for them.
pub(crate) fn codes_capped(log: &AskLog, link: Option<&str>) -> bool {
  item_held(log, link) >= 2
}

/// Whether the item with the digest `digest` and the link `link` needs a cold read now.
pub(crate) fn needs_read(log: &AskLog, digest: &str, link: Option<&str>) -> bool {
  let own: Vec<&AskRead> = log.window.iter().filter(|read| read.is_item_of(link)).collect();
  // Items that share a page share its link, so a sibling's read does not stand for this text. A text with no verdict of
  // its own takes any missing one on the link.
  let how_missing =
    own.iter().rev().filter(|read| read.digest == digest).find_map(|read| read.how_missing);
  if how_missing.unwrap_or_else(|| own.iter().any(|read| read.how_missing == Some(true))) {
    return true;
  }
  match item_held(log, link) {
    0 => !log.accepted.contains(digest),
    1 => !own.last().is_some_and(|read| !read.held && read.digest == digest),
    _ => false,
  }
}

#[cfg(test)]
mod tests {
  use charliebot_tasks::cold_read::LightProbe;
  use serde_json::{Value, json};

  use super::*;
  use crate::now_read::{NowFinding, NowRead, read_probe};
  use crate::now_rounds::{self, digest_of, split, verdict_read};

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

  /// An ask read that names a kind and closes its answer with `how_line`.
  fn how_read(digest: &str, link: &str, findings: &[&str], how_line: &str) -> CompactValue {
    CompactValue::from_value(&json!({
      "type": COLD_READ_CHECK,
      "name": cold_read::ASK,
      "item_sha256": digest,
      "link": link,
      "findings": findings,
      "answer": format!("Clear.\nKIND: takeoff\n{how_line}"),
    }))
  }

  #[test]
  fn a_missing_how_line_holds_and_the_line_names_the_missing_parts() {
    let item = json!({"text": "Approve the release"});
    let lines =
      holds(&item, "CODES: none\nHOW: missing WHY, EXAMPLE", &[], false).expect("the answer reads");

    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("missing WHY, EXAMPLE") && lines[0].contains("before the options"));
    for passing in ["HOW: shown", "HOW: no change"] {
      let answer = format!("CODES: none\n{passing}");
      assert!(holds(&item, &answer, &[], false).expect("the answer reads").is_empty());
    }
    assert!(holds(&item, "CODES: none", &[], false).is_err(), "no HOW line is a reader fault");
  }

  #[test]
  fn a_read_past_the_code_cap_holds_only_by_its_how_line() {
    let item = json!({"text": "Approve the release"});

    assert!(
      holds(&item, "CODES: F12\nHOW: shown", &[], true).expect("the answer reads").is_empty()
    );
    let lines = holds(&item, "CODES: F12\nHOW: missing NOW", &[], true).expect("the answer reads");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("missing NOW"), "{lines:?}");
  }

  #[test]
  fn a_missing_how_line_is_read_again_past_the_code_cap_until_it_passes() {
    let finding = "F12 stands without a gloss or a readable name";
    let link = "file:///a.html";
    let held = || how_read("a", link, &[finding], "HOW: missing WHY");
    let log = log_of(&[held(), held()]);

    assert!(codes_capped(&log, Some(link)));
    assert!(needs_read(&log, "a", Some(link)));
    assert!(needs_read(&log_of(&[held(), held(), held()]), "a", Some(link)));
    let passed = log_of(&[held(), held(), how_read("a", link, &[finding], "HOW: shown")]);
    assert!(!needs_read(&passed, "a", Some(link)));
    let unmarked = log_of(&[held(), held(), read("a", link, &[])]);
    assert!(needs_read(&unmarked, "a", Some(link)), "a read without the line clears nothing");
  }

  #[test]
  fn a_sibling_item_on_the_same_page_does_not_release_a_missing_how_line() {
    let finding = "F12 stands without a gloss or a readable name";
    let link = "file:///a.html";
    let log = log_of(&[
      how_read("a", link, &[finding], "HOW: missing WHY"),
      how_read("b", link, &[finding], "HOW: no change"),
    ]);

    assert!(codes_capped(&log, Some(link)));
    assert!(needs_read(&log, "a", Some(link)));
    assert!(needs_read(&log, "edited", Some(link)), "an edited text is read again too");
    assert!(!needs_read(&log, "b", Some(link)));
  }

  #[test]
  fn reads_held_only_by_their_how_line_leave_the_code_cap_unspent() {
    let link = "file:///a.html";
    let how_only = || how_read("a", link, &[], "HOW: missing WHY");
    let log = log_of(&[how_only(), how_only()]);

    assert!(!codes_capped(&log, Some(link)));
    assert!(needs_read(&log, "a", Some(link)));
  }

  #[tokio::test]
  async fn a_set_is_refused_at_every_submission_until_a_read_says_the_change_is_shown() {
    use crate::status::{record_item_check, set_status, unread_waiting};
    use crate::test_support::Home;

    let home = Home::new();
    let sid = home.manager("session", None).await;
    let item = json!({
      "text": "Pick the option",
      "context": "Options: batch the writes or keep.",
      "link": home.decision_link(),
      "kind": "takeoff",
    });
    let body = json!({"waiting": [item]}).to_string();

    for submission in 1..=4 {
      let unread = unread_waiting(&home.features, &sid, &body).await.expect("the unread query");
      assert_eq!(unread["unread"].as_array().map(Vec::len), Some(1), "submission {submission}");
      let answer = "CODES: F12\nKIND: takeoff\nHOW: missing WHY";
      record_item_check(&home.features, &sid, cold_read::ASK, &item, "synthetic-haiku", answer)
        .await
        .expect("the held read records");
      set_status(&home.features, &sid, &body).await.expect_err("the server refuses the set");
    }
    let unread = unread_waiting(&home.features, &sid, &body).await.expect("the unread query");
    assert_eq!(unread["codes_capped_links"], json!([item["link"]]));
    let answer = "CODES: none\nKIND: takeoff\nHOW: shown";
    record_item_check(&home.features, &sid, cold_read::ASK, &item, "synthetic-haiku", answer)
      .await
      .expect("the passing read records");
    set_status(&home.features, &sid, &body).await.expect("the repaired item stores");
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
    let log =
      log_of(&[read("a", "file:///a.html", &["F12 stands without a gloss or a readable name"])]);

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
    let log =
      log_of(&[read("a", "file:///a.html", &[finding]), read("a", "file:///a.html", &[finding])]);

    assert!(!needs_read(&log, "a", Some("file:///a.html")));
  }

  #[test]
  fn an_edited_text_of_the_same_page_keeps_its_count() {
    let finding = "F12 stands without a gloss or a readable name";
    let log =
      log_of(&[read("a", "file:///a.html", &[finding]), read("a", "file:///a.html", &[finding])]);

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

    let unread =
      unread_waiting(&home.features, &sid, &body).await.expect("the third submission's query");
    assert_eq!(unread["unread"], json!([]));
    set_status(&home.features, &sid, &body).await.expect("the third submission stores the item");
    let checks: Vec<Value> =
      home.events(&sid).into_iter().filter(|event| event["name"] == cold_read::ASK).collect();
    assert_eq!(checks.len(), 2);
    assert_eq!(checks[1]["findings"], json!(["F12 stands without a gloss or a readable name"]));
  }

  #[test]
  fn an_unjudged_read_is_read_again_and_a_second_one_stops_the_rounds() {
    let once = log_of(&[unjudged_read("a", "file:///a.html")]);
    let twice =
      log_of(&[unjudged_read("a", "file:///a.html"), unjudged_read("a", "file:///a.html")]);

    assert!(
      needs_read(&once, "a", Some("file:///a.html")),
      "the first unjudged read asks for a re-read"
    );
    assert!(
      !needs_read(&twice, "a", Some("file:///a.html")),
      "the second leaves the judgement to the status set"
    );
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
    let log = log_of(&[
      read("a", "file:///a.html", &[finding]),
      tool_result(),
      read("a", "file:///a.html", &[finding]),
    ]);

    assert!(
      !needs_read(&log, "a", Some("file:///a.html")),
      "two held reads reach the limit across a tool result"
    );
  }

  #[test]
  fn a_real_user_message_between_two_held_reads_clears_the_count() {
    let finding = "F12 stands without a gloss or a readable name";
    let log = log_of(&[
      read("a", "file:///a.html", &[finding]),
      user(),
      read("a", "file:///a.html", &[finding]),
    ]);

    assert!(needs_read(&log, "a", Some("file:///a.html")), "the user's message starts a new count");
  }

  /// A Now read of the text with digest `digest`: its refusal lines, its answer, and the backend that gave it.
  fn now_read(digest: &str, findings: &[&str], answer: &str) -> CompactValue {
    CompactValue::from_value(&json!({
      "type": COLD_READ_CHECK,
      "name": cold_read::NOW,
      (NOW_SHA256): digest,
      "findings": findings,
      "answer": answer,
      "backend": "probe-option",
    }))
  }

  /// The stored status that changed the Now.
  fn stored_now() -> CompactValue {
    CompactValue::from_value(&json!({"type": WEB_STATUS, (WEB_STATUS_CHANGED): ["now"]}))
  }

  /// The fake model's Now probe: one light backend that answers `answer`.
  fn answering(answer: &str) -> LightProbe {
    LightProbe {
      attempts: Vec::new(),
      backend_id: Some("probe-option".to_string()),
      answer: Some(answer.to_string()),
    }
  }

  /// One Now read against the window `events`, which is recorded whatever its verdict. A text the window read is
  /// replayed; any other text is read by the fake model, which answers `answer` and counts the read in `probes`. Returns
  /// the holding findings and the listed shorthands.
  fn record_read(
    events: &mut Vec<CompactValue>,
    text: &str,
    answer: &str,
    probes: &mut usize,
  ) -> (Vec<NowFinding>, Vec<NowFinding>) {
    let digest = digest_of(text);
    let round = now_round(&log_of(events), &digest);
    let verdict = verdict_read(round.replay.as_ref(), || {
      *probes += 1;
      read_probe("probe", "system", |_, _, _| Ok(answering(answer)))
    })
    .expect("the fake model answers");
    let NowRead::Answered(answered) = verdict else { panic!("the fake model answers") };
    let lines = now_rounds::recorded_findings(&answered.answer).expect("the answer is readable");
    let quotes: Vec<&str> = lines.iter().map(String::as_str).collect();
    events.push(now_read(&digest, &quotes, &answered.answer));
    split(answered.reading.findings, round.held_reads)
  }

  /// One Now submission: `record_read`, and a set that nothing holds stores, which the stored status records.
  fn submit(
    events: &mut Vec<CompactValue>,
    text: &str,
    answer: &str,
    probes: &mut usize,
  ) -> (Vec<NowFinding>, Vec<NowFinding>) {
    let (holds, listed) = record_read(events, text, answer, probes);
    if holds.is_empty() {
      events.push(stored_now());
    }
    (holds, listed)
  }

  fn quotes(findings: &[NowFinding]) -> Vec<&str> {
    findings.iter().map(|finding| finding.quote.as_str()).collect()
  }

  /// A four-question Now answer whose question `number` gives `line`, and whose other questions find nothing.
  fn answer_to(number: usize, line: &str) -> String {
    (1..=4)
      .map(|n| if n == number { format!("({n}) {line}") } else { format!("({n}) none") })
      .collect::<Vec<_>>()
      .join("\n")
  }

  #[test]
  fn a_now_read_counts_as_held_only_when_it_has_findings_and_items_do_not_count_toward_it() {
    let finding = "F12 stands without a gloss or a readable name";
    let log = log_of(&[
      read("a", "file:///a.html", &[finding]),
      now_read("b", &["协议 25 stands without a gloss or a readable name"], "ans"),
      now_read("c", &[], "ans"),
    ]);

    assert_eq!(now_round(&log, "d").held_reads, 1);
  }

  #[test]
  fn a_submitted_now_text_the_window_read_replays_its_recorded_answer_and_another_text_does_not() {
    let log = log_of(&[now_read(
      "a",
      &["协议 25 stands without a gloss or a readable name"],
      "(2) \"协议 25\"",
    )]);

    assert_eq!(
      now_round(&log, "a").replay,
      Some(Replay { answer: "(2) \"协议 25\"".to_string(), backend: "probe-option".to_string() })
    );
    assert_eq!(now_round(&log, "b").replay, None);
  }

  #[test]
  fn a_user_message_restarts_the_now_count_and_its_replay() {
    let log = log_of(&[now_read("a", &["x"], "ans"), now_read("b", &["x"], "ans"), user()]);
    let round = now_round(&log, "a");

    assert_eq!((round.held_reads, round.replay), (0, None));
  }

  #[test]
  fn a_stored_now_restarts_the_now_count_and_leaves_the_item_count_as_it_was() {
    let finding = "F12 stands without a gloss or a readable name";
    let log = log_of(&[
      read("a", "file:///a.html", &[finding]),
      read("a", "file:///a.html", &[finding]),
      now_read("n", &["x"], "ans"),
      now_read("m", &["x"], "ans"),
      stored_now(),
    ]);

    assert_eq!(now_round(&log, "n").held_reads, 0);
    assert!(
      !needs_read(&log, "a", Some("file:///a.html")),
      "the two item holds keep their count across a stored Now"
    );
  }

  #[test]
  fn a_now_read_neither_accepts_nor_holds_a_waiting_item() {
    let log = log_of(&[now_read("a", &[], "ans")]);

    assert!(
      needs_read(&log, "a", Some("file:///a.html")),
      "a Now read with the item's digest does not accept the item"
    );
  }

  #[test]
  fn a_resubmitted_now_text_gets_its_recorded_verdict_without_a_new_read() {
    let mut events = Vec::new();
    let mut probes = 0;
    let text = "Plan the release. 协议 25 is the next step.";
    let (first, _) = submit(&mut events, text, &answer_to(2, "\"协议 25\""), &mut probes);
    let (again, _) = submit(&mut events, text, &answer_to(2, "\"C9\""), &mut probes);

    assert_eq!(probes, 1, "the resubmitted text is not read again");
    assert_eq!(again, first);
  }

  #[test]
  fn a_user_action_or_rule_wording_finding_holds_below_the_limit_and_lists_at_it() {
    let mut events = Vec::new();
    let mut probes = 0;
    for count in 0..2 {
      let text = format!("Plan the release, read {count}.");
      let (holds, listed) =
        submit(&mut events, &text, &answer_to(1, "\"Pick A or B on the plan page.\""), &mut probes);
      assert_eq!(quotes(&holds), ["\"Pick A or B on the plan page.\""], "submission {count}");
      assert!(listed.is_empty(), "submission {count}");
    }
    let (holds, listed) = submit(
      &mut events,
      "Plan the release, third read.",
      &answer_to(1, "\"Pick A or B on the plan page.\""),
      &mut probes,
    );
    assert!(holds.is_empty(), "the third submission lists its finding");
    assert_eq!(quotes(&listed), ["\"Pick A or B on the plan page.\""]);
    let (holds, listed) = submit(
      &mut events,
      "Plan the release, rule wording.",
      &answer_to(4, "\"Reply to withdraw.\""),
      &mut probes,
    );
    assert_eq!(quotes(&holds), ["\"Reply to withdraw.\""], "the store restarted the count");
    assert!(listed.is_empty());
  }

  #[test]
  fn a_claim_only_read_is_not_a_held_read() {
    let mut events = Vec::new();
    let mut probes = 0;
    let text = "Plan the release. A child reports back here.";
    let (holds, listed) = record_read(
      &mut events,
      text,
      &answer_to(3, "\"The worker reports back here.\""),
      &mut probes,
    );

    assert!(holds.is_empty() && listed.is_empty());
    assert_eq!(now_round(&log_of(&events), &digest_of(text)).held_reads, 0);
  }

  #[test]
  fn a_tool_result_between_two_held_now_reads_keeps_the_count_at_the_limit() {
    let mut events = Vec::new();
    let mut probes = 0;
    let (first, _) =
      record_read(&mut events, "Plan A. 协议 25.", &answer_to(2, "\"协议 25\""), &mut probes);
    events.push(tool_result());
    let (second, _) =
      record_read(&mut events, "Plan B. DCL.", &answer_to(2, "\"DCL\""), &mut probes);
    let (holds, listed) = submit(&mut events, "Plan C. C1.", &answer_to(2, "\"C1\""), &mut probes);

    assert_eq!(quotes(&first), ["\"协议 25\""]);
    assert_eq!(quotes(&second), ["\"DCL\""]);
    assert!(holds.is_empty(), "two held reads reach the limit across a tool result");
    assert_eq!(quotes(&listed), ["\"C1\""]);
  }

  #[test]
  fn a_real_user_message_between_two_held_now_reads_starts_the_count_again() {
    let mut events = Vec::new();
    let mut probes = 0;
    record_read(&mut events, "Plan A. 协议 25.", &answer_to(2, "\"协议 25\""), &mut probes);
    record_read(&mut events, "Plan B. DCL.", &answer_to(2, "\"DCL\""), &mut probes);
    events.push(user());
    let (holds, listed) = submit(&mut events, "Plan C. C1.", &answer_to(2, "\"C1\""), &mut probes);

    assert_eq!(quotes(&holds), ["\"C1\""], "the user's message starts a new count, so C1 holds");
    assert!(listed.is_empty());
  }

  /// An opening read of the page `link` names: its findings decide whether it holds.
  fn opening_read(digest: &str, link: &str, findings: &[&str]) -> CompactValue {
    CompactValue::from_value(&json!({
      "type": COLD_READ_CHECK,
      "name": cold_read::OPENING,
      "item_sha256": digest,
      "link": link,
      "findings": findings,
    }))
  }

  #[test]
  fn opening_reads_count_held_only_with_findings_and_per_link() {
    let log = log_of(&[
      opening_read("a", "file:///a.html", &["term"]),
      opening_read("b", "file:///a.html", &[]),
      opening_read("c", "file:///b.html", &["term"]),
      opening_read("d", "file:///b.html", &["term"]),
      now_read("n", &["x"], "ans"),
    ]);

    assert_eq!(opening_held(&log, Some("file:///a.html")), 1);
    assert_eq!(opening_held(&log, Some("file:///b.html")), 2);
    assert_eq!(opening_held(&log, None), 0);
    assert_eq!(now_round(&log, "x").held_reads, 1, "an opening read is no Now read");
  }

  #[test]
  fn a_user_message_restarts_the_opening_count() {
    let log = log_of(&[
      opening_read("a", "file:///a.html", &["term"]),
      opening_read("b", "file:///a.html", &["term"]),
      user(),
    ]);

    assert_eq!(opening_held(&log, Some("file:///a.html")), 0);
  }

  /// The 12-15 case of session 8dcbbccc: three submissions of one Now whose shorthands were quoted in its FAIL lines. The
  /// first held two shorthands, the second held a different one, and the third held one shorthand and stored, with the
  /// listed line naming it. The Now texts are not in the log, so each submission gets a text that stands for its read.
  #[test]
  fn the_case_of_12_15_holds_twice_with_different_shorthands_then_stores_and_lists_the_shorthand() {
    let mut events = Vec::new();
    let mut probes = 0;
    let first = "RSS 观察窗 submission one, with the gate and the RSS record chain.";
    let second = "RSS 观察窗 submission two, with the record chain only.";
    let third = "RSS 观察窗 submission three, with the host3 gate.";

    let (holds, listed) = submit(
      &mut events,
      first,
      "(2) \"闸门 9965af1e\"\n(2) \"RSS 记录链 r55\"\n(1) none\n(3) none\n(4) none",
      &mut probes,
    );
    assert_eq!(
      (quotes(&holds), listed.len(), probes),
      (vec!["\"闸门 9965af1e\"", "\"RSS 记录链 r55\""], 0, 1)
    );
    let (holds, listed) =
      submit(&mut events, second, "(2) \"r55\"\n(1) none\n(3) none\n(4) none", &mut probes);
    assert_eq!((quotes(&holds), listed.len(), probes), (vec!["\"r55\""], 0, 2));
    let (holds, listed) = submit(
      &mut events,
      third,
      "(2) \"host3 空间闸门（触发器 ID 9965af1e）\"\n(1) none\n(3) none\n(4) none",
      &mut probes,
    );

    assert!(holds.is_empty(), "the third submission holds nothing");
    assert_eq!(quotes(&listed), ["\"host3 空间闸门（触发器 ID 9965af1e）\""]);
    assert_eq!(
      now_round(&log_of(&events), &digest_of(first)).held_reads,
      0,
      "the stored Now restarts the count"
    );
  }
}
