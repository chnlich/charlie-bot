//! The Remaining reminder, the server's half. After a `web status set` call, the read-budget hook asks the status read
//! for the session's reminder. The reminder is set when the turn's latest Remaining cold read answered no, and either no
//! list was stored after that read, or the stored list is the list the read judged. It reads the cold-read record and
//! the stored history, never a tool's output, and it neither blocks a turn nor refuses a set.

use std::env::VarError;

use anyhow::anyhow;
use charliebot_core::event_types::{COLD_READ_CHECK, MASTER_DONE, WEB_STATUS};
use charliebot_core::text_repr::sha256_bytes_hex;
use charliebot_services::FeatureContext;
use charliebot_store::CompactValue;
use charliebot_tasks::cold_read;
use serde_json::{Value, json};

use crate::cold_read_record::{cold_read_record_name, remaining_read_text};
use crate::reply_history;
use crate::status_record::{REMAINING_SHA256, WebStatus};

/// The switch that turns the reminder on or off: unset means on, and `0` or `false` (any case) off.
pub const ENABLE_REMAINING_REMINDER: &str = "ENABLE_REMAINING_REMINDER";

/// The status read's reminder field, and the query parameter that asks for it. The answer carries the field as the
/// reminder's text, or `null` when no reminder applies.
pub const REMINDER_FIELD: &str = "remaining_reminder";

/// The digest field that only a Remaining cold-read record carries. A session log line without it holds no Remaining
/// read, so the hook has no reminder to ask the server for.
pub const REMAINING_READ_FIELD: &str = REMAINING_SHA256;

/// The reminder's opening: the outcome the agent takes and the boundary the reminder keeps.
const REMINDER_OPENING: &str = concat!(
  "Remaining reminder. This turn's cold read of the Remaining list answered no: update Remaining for each change and ",
  "each item the answer names. The answer is advice; the turn is not blocked.",
);

/// The reminder for a session whose stored Remaining list is `stored`, or `None` when no reminder applies.
/// Its answer needs only turn boundaries, Remaining cold reads and status writes, so it reads those event types only.
pub async fn reminder(
  features: &FeatureContext,
  session_id: &str,
  stored: &[String],
) -> anyhow::Result<Option<String>> {
  if !enabled_from_env() {
    return Ok(None);
  }
  let loaded = reply_history::facts_of_types(
    features,
    session_id,
    &[MASTER_DONE, COLD_READ_CHECK, WEB_STATUS],
  )
  .await?;
  let turn_start = loaded
    .iter()
    .rposition(|event| event.get("type").and_then(CompactValue::as_str) == Some(MASTER_DONE))
    .map_or(0, |index| index + 1);
  let Some(read_index) = (turn_start..loaded.len())
    .rev()
    .find(|&index| cold_read_record_name(&loaded[index]) == Some(cold_read::REMAINING))
  else {
    return Ok(None);
  };
  let record = loaded[read_index].to_value();
  let answer = record
    .get("answer")
    .and_then(Value::as_str)
    .ok_or_else(|| anyhow!("a Remaining cold-read record carries no answer"))?;
  if !answer_says_no(answer) {
    return Ok(None);
  }
  let stored_since_read = loaded[read_index + 1..].iter().any(is_web_status);
  if stored_since_read && !judged_list_is_stored(&record, stored, &loaded[..read_index])? {
    return Ok(None);
  }
  let record_id = record
    .get("id")
    .and_then(Value::as_str)
    .ok_or_else(|| anyhow!("a Remaining cold-read record carries no id"))?;
  tracing::info!(session = %session_id, record = record_id, "remaining_reminder_given");
  Ok(Some(format!("{REMINDER_OPENING}\nThe answer:\n{answer}")))
}

/// Whether the record's digest is the digest of the stored list: the list the read judged, with or without the list it
/// replaced. The replaced list is the one the latest status event before the read stored.
fn judged_list_is_stored(
  record: &Value,
  stored: &[String],
  before_read: &[impl AsRef<CompactValue>],
) -> anyhow::Result<bool> {
  let digest = record
    .get(REMAINING_SHA256)
    .and_then(Value::as_str)
    .ok_or_else(|| anyhow!("a Remaining cold-read record carries no {REMAINING_SHA256}"))?;
  let stored = list_values(stored);
  let previous = list_values(&previous_remaining(before_read)?);
  let unchanged = remaining_read_text(&stored, None);
  let changed = remaining_read_text(&stored, Some(&previous));
  Ok([unchanged, changed].iter().any(|text| sha256_bytes_hex(text.as_bytes()) == digest))
}

/// The Remaining list the latest status event before the read stored, or an empty list when no status was stored.
fn previous_remaining(before_read: &[impl AsRef<CompactValue>]) -> anyhow::Result<Vec<String>> {
  let Some(event) = before_read.iter().rev().find(|event| is_web_status(event.as_ref())) else {
    return Ok(Vec::new());
  };
  let payload = event.as_ref().get(WEB_STATUS).map(CompactValue::to_value).unwrap_or(Value::Null);
  Ok(serde_json::from_value::<WebStatus>(payload)?.remaining)
}

fn is_web_status(event: &CompactValue) -> bool {
  event.get("type").and_then(CompactValue::as_str) == Some(WEB_STATUS)
}

fn list_values(list: &[String]) -> Vec<Value> {
  list.iter().map(|item| json!(item)).collect()
}

/// Whether an answer opens with no: `no` as a whole word, or one of the Chinese answers 否, 不是 and 不完整. Whitespace
/// and the markup characters that lead a rendered answer do not count.
fn answer_says_no(answer: &str) -> bool {
  let head = answer.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, '*' | '#' | '>'));
  let opens_with_no = head.get(..2).is_some_and(|word| word.eq_ignore_ascii_case("no"))
    && !head[2..].starts_with(char::is_alphanumeric);
  opens_with_no || ["否", "不是", "不完整"].iter().any(|word| head.starts_with(word))
}

/// Whether the switch leaves the reminder on: unset means on, and `0` or `false` (any case) off.
fn enabled_from_env() -> bool {
  enabled_from_value(std::env::var(ENABLE_REMAINING_REMINDER))
}

fn enabled_from_value(value: Result<String, VarError>) -> bool {
  match value {
    Ok(value) => {
      let value = value.trim();
      value != "0" && !value.eq_ignore_ascii_case("false")
    }
    Err(VarError::NotPresent | VarError::NotUnicode(_)) => true,
  }
}

#[cfg(test)]
mod tests {
  use charliebot_core::event_types::TASK_CLOSED;

  use super::*;
  use crate::status;
  use crate::test_support::Home;

  #[test]
  fn a_whole_word_no_or_a_chinese_no_opens_the_answer() {
    assert!(answer_says_no("no. The milestone #5588 is missing."));
    assert!(answer_says_no("  **No** — the list is short"));
    assert!(answer_says_no("# No"));
    assert!(answer_says_no("否。里程碑缺一项"));
    assert!(answer_says_no("不是，列表没变"));
    assert!(answer_says_no("不完整"));
    assert!(!answer_says_no("yes, the list shows every change"));
    assert!(!answer_says_no("Nothing changed"), "no must be a whole word");
    assert!(!answer_says_no("note: no change"), "no must open the answer");
    assert!(!answer_says_no(""));
  }

  #[test]
  fn the_switch_is_on_unless_0_or_false_turns_it_off() {
    assert!(enabled_from_value(Err(std::env::VarError::NotPresent)));
    assert!(enabled_from_value(Ok("1".to_string())));
    assert!(!enabled_from_value(Ok("0".to_string())));
    assert!(!enabled_from_value(Ok(" FALSE ".to_string())));
  }

  #[test]
  fn the_judged_digest_matches_the_unchanged_and_the_changed_list() {
    let stored = vec!["Build".to_string(), "Test".to_string()];
    let unchanged = sha256_bytes_hex(remaining_read_text(&list_values(&stored), None).as_bytes());
    let record = json!({(REMAINING_SHA256): unchanged});
    let no_events: [CompactValue; 0] = [];
    assert!(judged_list_is_stored(&record, &stored, &no_events).unwrap());

    let previous = vec!["Build".to_string()];
    let changed_text = remaining_read_text(&list_values(&stored), Some(&list_values(&previous)));
    let changed = json!({(REMAINING_SHA256): sha256_bytes_hex(changed_text.as_bytes())});
    let status_event =
      json!({"type": WEB_STATUS, (WEB_STATUS): {"remaining": ["Build"], "waiting": []}});
    let before = [CompactValue::from_value(&status_event)];
    assert!(
      judged_list_is_stored(&changed, &stored, &before).unwrap(),
      "the replaced list is the prior status"
    );
    assert!(!judged_list_is_stored(&changed, &["Other".to_string()], &before).unwrap());
  }

  /// The reminder the status read answers for the session.
  async fn reminder_of(home: &Home, session_id: &str) -> Option<String> {
    let answer = status::read_status_with_reminder(&home.features, session_id)
      .await
      .expect("the status reads");
    answer[REMINDER_FIELD].as_str().map(str::to_string)
  }

  fn values(list: &[&str]) -> Vec<Value> {
    list.iter().map(|item| json!(item)).collect()
  }

  /// Records one Remaining cold read of `list`, against `previous` when the set changed the list, with `answer` and the
  /// ownership line that every read carries, which names no item.
  async fn read_remaining(
    home: &Home,
    session_id: &str,
    list: &[&str],
    previous: Option<&[&str]>,
    answer: &str,
  ) {
    let text = remaining_read_text(&values(list), previous.map(values).as_deref());
    let answer = format!("{answer}\nOWNERSHIP: none");
    status::record_remaining_check(&home.features, session_id, &text, "synthetic-haiku", &answer)
      .await
      .expect("the read records");
  }

  /// Stores `list` as the session's Remaining, after a read that judged it against `previous`.
  async fn store_list(home: &Home, session_id: &str, previous: &[&str], list: &[&str]) {
    read_remaining(home, session_id, list, Some(previous), "Yes.").await;
    let text = json!({"goal": "Ship", "remaining": list}).to_string();
    status::set_status(&home.features, session_id, &text).await.expect("the list stores");
  }

  /// Whether a bare goal set echoes `remaining_missing: true`.
  async fn echoes_missing(home: &Home, session_id: &str) -> bool {
    let echo = status::set_status(&home.features, session_id, r#"{"goal": "Ship"}"#)
      .await
      .expect("the set stores");
    echo["remaining_missing"] == json!(true)
  }

  #[tokio::test]
  async fn a_no_answer_reminds_while_nothing_is_stored_after_its_read() {
    let home = Home::new();
    let session = home.manager("reminded", None).await;
    store_list(&home, &session, &[], &["Build"]).await;
    read_remaining(
      &home,
      &session,
      &["Build", "Test"],
      Some(&["Build"]),
      "No. Milestone #5588 is missing.",
    )
    .await;
    let reminder = reminder_of(&home, &session).await.expect("a no answer reminds");
    assert_eq!(
      reminder,
      format!("{REMINDER_OPENING}\nThe answer:\nNo. Milestone #5588 is missing.\nOWNERSHIP: none")
    );
  }

  #[tokio::test]
  async fn a_no_answer_reminder_is_unchanged_when_its_history_is_archived() {
    let home = Home::new();
    let session = home.manager("archived-reminder", None).await;
    store_list(&home, &session, &[], &["Build"]).await;
    read_remaining(&home, &session, &["Build", "Test"], Some(&["Build"]), "No. Test is missing.")
      .await;
    let before = reminder_of(&home, &session).await;

    let far_future =
      charliebot_store::metadata::UtcDateTime::parse("2100-01-01T00:00:00Z").unwrap();
    home
      .features
      .store
      .archive_events_before(&session, far_future)
      .await
      .unwrap()
      .expect("the history archives");

    assert_eq!(reminder_of(&home, &session).await, before);
  }

  #[tokio::test]
  async fn a_no_answer_reminds_when_the_stored_list_is_the_judged_list() {
    let home = Home::new();
    let session = home.manager("judged", None).await;
    store_list(&home, &session, &[], &["Build"]).await;
    read_remaining(&home, &session, &["Build", "Test"], Some(&["Build"]), "No. Test is missing.")
      .await;
    status::set_status(
      &home.features,
      &session,
      r#"{"goal": "Ship", "remaining": ["Build", "Test"]}"#,
    )
    .await
    .expect("the judged list stores");
    assert!(reminder_of(&home, &session).await.is_some(), "the stored list is the judged list");
  }

  #[ignore = "integration"]
  #[tokio::test]
  async fn a_no_answer_goes_silent_once_a_different_list_is_read_and_stored_after_it() {
    let home = Home::new();
    let session = home.manager("replaced", None).await;
    store_list(&home, &session, &[], &["Build"]).await;
    read_remaining(&home, &session, &["Build", "Test"], Some(&["Build"]), "No. Test is missing.")
      .await;
    store_list(&home, &session, &["Build"], &["Build", "Test", "Deploy"]).await;
    assert_eq!(reminder_of(&home, &session).await, None, "the later list's own read answered yes");
  }

  #[tokio::test]
  async fn a_yes_answer_or_a_read_in_an_earlier_turn_reminds_nothing() {
    let home = Home::new();
    let yes = home.manager("yes", None).await;
    store_list(&home, &yes, &[], &["Build"]).await;
    read_remaining(&home, &yes, &["Build", "Test"], Some(&["Build"]), "Yes. Every change shows.")
      .await;
    assert_eq!(reminder_of(&home, &yes).await, None);

    let earlier = home.manager("earlier", None).await;
    read_remaining(&home, &earlier, &["Build"], Some(&[]), "No. Build is missing.").await;
    home.append(&earlier, json!({"type": MASTER_DONE})).await;
    assert_eq!(
      reminder_of(&home, &earlier).await,
      None,
      "a read before the turn's master_done does not carry over"
    );
  }

  #[tokio::test]
  async fn remaining_missing_follows_the_task_closed_overlay_and_an_archived_ancestor() {
    let home = Home::new();
    let open = home.manager("open", None).await;
    let closed = home.manager("closed", None).await;
    let under_closed = home.child(&closed, "under closed").await;
    home.append(&closed, json!({"type": TASK_CLOSED, "outcome": "completed"})).await;
    assert!(echoes_missing(&home, &open).await, "an open goal with an empty list echoes true");
    assert!(
      !echoes_missing(&home, &closed).await,
      "a task_closed session echoes false with its metadata active"
    );
    assert!(
      !echoes_missing(&home, &under_closed).await,
      "a session under a closed ancestor echoes false"
    );
  }
}
