//! The web session's turn-end checks: the web reply to each user message the turn received (`web-reply`), the status
//! set or confirm that ends the turn (`web-status`), and the status sets that store the Waiting on you and Remaining
//! lists after the turn's last input (`status-reread`).
//!
//! All three are names in the turn-end check list, and the web contribution answers each one in process from the
//! shared input (`TurnInput`). `web-reply` also checks delegation events, pending triggers and direct children for a
//! post-receipt async handoff. The two status checks judge a turn only when the session's status is a day old
//! (`status_age`); a fresher status passes both without a status command. A first miss blocks the turn with the reason.
//! A second miss passes: `web-reply` then shows the user the no-reply notice, `web-status` passes quietly, and
//! `status-reread` shows the lists it left. A continuation that failed is a second miss too: `web-status` then shows
//! its notice, so the failed turn never passes. A turn with a close request, a switch check turn, and a turn that
//! exits with an error other than a failed continuation, pass all three checks.

use std::collections::HashSet;
use std::sync::Arc;

use anyhow::Context;
use charliebot_core::event_types::{
  self, INPUT_EVENT_ID, OWNER_RUN_ID, TASK_CLOSE_REQUESTED, TURN_HOOKS, WEB_REPLY,
  WEB_REPLY_NOTICE, WEB_STATUS, WEB_STATUS_CHANGED, WEB_STATUS_CONFIRMED,
};
use charliebot_services::FeatureContext;
use charliebot_services::turn::{CheckResult, TurnInput};
use charliebot_store::compact::CompactValue;
use charliebot_store::metadata::UtcDateTime;
use charliebot_store::reply_order;
use charliebot_store::{ChatEvent, Store};
use charliebot_tasks::session_turn::RECEIVED_AT_FIELD;
use charliebot_tasks::task_input_prompt::input_text;
use charliebot_tasks::turn_hooks::{last_received_index, received_receipts};
use serde_json::{Value, json};

use crate::handoff;
use crate::reply;
use crate::reply_history;
use crate::status_age::status_command_due;
use crate::status_record::{REMAINING_FIELD, WAITING_FIELD};

/// The entry that checks each user message of the turn has a web reply.
pub const WEB_REPLY_ENTRY: &str = "web-reply";
/// The entry that checks the turn ran a status set or confirm when the status is a day old.
pub const WEB_STATUS_ENTRY: &str = "web-status";
/// The entry that checks a turn which received an input stored a status set after it that names each list the turn must
/// store: Waiting on you and Remaining. It judges a turn only when the status is a day old.
pub const STATUS_REREAD_ENTRY: &str = "status-reread";

/// The status instruction that ends a status reminder.
const STATUS_SENTENCES: &str = concat!(
  "Run `charliebot web status set` when Goal, Remaining, Now or Waiting on you differs from the stored status, ",
  "or when the turn received an input and Waiting on you or Remaining holds items. ",
  "Otherwise run `charliebot web status confirm`. Either command covers the next 24 hours."
);

/// The reason the `web-status` check blocks a turn that recorded no status set or confirm while one was due.
fn status_reminder_text() -> String {
  format!(
    "Session status reminder: the session status was last set or confirmed 24 hours ago or longer, or never, and \
     your last turn ended without a status set or confirm. {STATUS_SENTENCES}"
  )
}

/// The notice of a `web-status` miss that follows a failed continuation: the turn that answered the reminder ended in
/// an error, so no status was set.
const FAILED_CONTINUATION_STATUS_NOTICE: &str = concat!(
  "Session status check: the continuation of your last turn ended in an error, so no status was set. ",
  "The panel shows the state the last turn read back."
);

/// Whether this is a turn of the switch's own checks, the probe turn or the chat check's turn: the session has its
/// status checks off, and the turn received a message whose `request_id` is that check's for this session. A session
/// with status checks on is never a check, whatever `request_id` a caller sends it.
fn switch_check_turn(input: &TurnInput) -> bool {
  let prefixes =
    [event_types::SWITCH_PROBE_REQUEST_PREFIX, event_types::SWITCH_CHAT_CHECK_REQUEST_PREFIX];
  !input.status_checks
    && input.turn.iter().any(|event| {
      event[event_types::REQUEST_ID].as_str().is_some_and(|id| {
        prefixes
          .iter()
          .any(|prefix| event_types::is_switch_check_request(id, prefix, &input.session_id))
      })
    })
}

/// Whether the web checks judge this turn: the turn exited cleanly or as a failed continuation, it left no close
/// request, and it is no turn of the switch's checks. Those prove that a run launches and the model answers, so a
/// follow-up prompt only spends their time limit, and its notice would leave the check session unread. A read-only run is judged too: its web reply and status set are writes to the
/// operator's page, which the gate admits. Every web check reads its scope here. The contribution runs these checks
/// only on manager sessions, so each check that reads this scope passes on every other session.
pub fn web_turn_checks_apply(input: &TurnInput) -> bool {
  input.exit_is_judged()
    && !switch_check_turn(input)
    && !input.turn.iter().any(|event| event["type"] == TASK_CLOSE_REQUESTED)
}

/// Whether the turn already blocked on the entry `name`: a `turn_hooks` record of this turn holds its block.
pub(crate) fn blocked_before(turn: &[Value], name: &str) -> bool {
  turn.iter().any(|event| {
    event["type"] == TURN_HOOKS
      && event["results"].as_array().is_some_and(|results| {
        results.iter().any(|result| result["name"] == name && result["result"] == "block")
      })
  })
}

/// The `web-reply` entry: each user message the turn received has a web reply later than its receipt, or an async
/// handoff after its receipt (`handoff::has_async_handoff_after`). The first miss blocks with the nudge text of each
/// open message; a miss after that passes with the notice.
pub async fn check_web_reply(
  features: &Arc<FeatureContext>,
  input: &TurnInput,
) -> anyhow::Result<CheckResult> {
  if !web_turn_checks_apply(input) {
    return Ok(CheckResult::Pass);
  }
  let open = open_user_messages(features, &input.session_id, &input.turn).await?;
  if open.is_empty() {
    return Ok(CheckResult::Pass);
  }
  if blocked_before(&input.turn, WEB_REPLY_ENTRY) {
    return Ok(CheckResult::Notice(reply::NOTICE_TEXT.to_string()));
  }
  let reasons: Vec<String> = open.iter().map(|(_, text)| reply::nudge_text(text)).collect();
  Ok(CheckResult::Block(reasons.join("\n\n")))
}

/// The `web-status` entry: a turn whose status command is due at `now` (`status_command_due`) ran a status set or
/// confirm. The first miss blocks with the reminder. A miss after that passes quietly, unless the turn is a failed
/// continuation, which shows the notice that no status was set.
pub fn check_web_status(input: &TurnInput, now: UtcDateTime) -> CheckResult {
  if !web_turn_checks_apply(input) || !status_command_due(input, now) {
    return CheckResult::Pass;
  }
  let recorded = input
    .turn
    .iter()
    .any(|event| event["type"] == WEB_STATUS || event["type"] == WEB_STATUS_CONFIRMED);
  if recorded {
    return CheckResult::Pass;
  }
  if blocked_before(&input.turn, WEB_STATUS_ENTRY) {
    return if input.continuation_failed {
      CheckResult::Notice(FAILED_CONTINUATION_STATUS_NOTICE.to_string())
    } else {
      CheckResult::Pass
    };
  }
  CheckResult::Block(status_reminder_text())
}

/// The `status-reread` entry: a turn whose status command is due at `now` (`status_command_due`) and that received an
/// input stores a status set after its last input that names each non-empty list the turn must store
/// (`required_lists`), whatever the kind of that input. A confirm, a set stored
/// before the last input, and a set that printed its cold read and stored nothing do not count. The first miss blocks
/// with the reason; a miss after that passes with the notice of the lists left. A parent-approved session's Waiting on
/// you list is exempt: its status set refuses a non-empty list, so the reason could not be met.
pub fn check_status_reread(input: &TurnInput, now: UtcDateTime) -> CheckResult {
  if !web_turn_checks_apply(input) || !status_command_due(input, now) {
    return CheckResult::Pass;
  }
  let Some(last) = last_received_index(&input.turn) else {
    return CheckResult::Pass;
  };
  let after = &input.turn[last + 1..];
  let unset: Vec<StatusList> =
    required_lists(input).into_iter().filter(|list| !names_list(after, list.key)).collect();
  if unset.is_empty() {
    return CheckResult::Pass;
  }
  if blocked_before(&input.turn, STATUS_REREAD_ENTRY) {
    return CheckResult::Notice(left_items_notice(&unset));
  }
  CheckResult::Block(reread_reason(input, last, &unset))
}

/// A non-empty list of the stored status that a turn with an input stores again after the input: its key in the status
/// payload and in a set's `web_status_changed`, its label in the reason and the notice, and its item texts.
struct StatusList {
  key: &'static str,
  label: &'static str,
  items: Vec<String>,
}

/// The lists that a turn with an input must store: each non-empty list of the stored status. A parent-approved
/// session's Waiting on you list is not one of them.
fn required_lists(input: &TurnInput) -> Vec<StatusList> {
  let mut lists = Vec::new();
  if !input.parent_approved {
    lists.push(StatusList {
      key: WAITING_FIELD,
      label: "Waiting on you",
      items: waiting_texts(&input.status),
    });
  }
  lists.push(StatusList {
    key: REMAINING_FIELD,
    label: "Remaining",
    items: remaining_texts(&input.status),
  });
  lists.retain(|list| !list.items.is_empty());
  lists
}

/// Whether a set stored in `events` names the list `key` in its changed fields.
fn names_list(events: &[Value], key: &str) -> bool {
  events.iter().any(|event| {
    event["type"] == WEB_STATUS
      && event[WEB_STATUS_CHANGED]
        .as_array()
        .is_some_and(|changed| changed.iter().any(|item| item.as_str() == Some(key)))
  })
}

/// The text of each Waiting on you item of the stored status payload, in list order.
fn waiting_texts(status: &Value) -> Vec<String> {
  status[WAITING_FIELD]
    .as_array()
    .into_iter()
    .flatten()
    .map(|item| item["text"].as_str().unwrap_or_default().to_string())
    .collect()
}

/// The text of each Remaining milestone of the stored status payload, in list order.
fn remaining_texts(status: &Value) -> Vec<String> {
  status[REMAINING_FIELD]
    .as_array()
    .into_iter()
    .flatten()
    .map(|item| item.as_str().unwrap_or_default().to_string())
    .collect()
}

/// The names of the unset lists as the reason and the notice write them: `the Remaining list`, or
/// `the Waiting on you and Remaining lists`.
fn list_names(unset: &[StatusList]) -> String {
  let labels: Vec<&str> = unset.iter().map(|list| list.label).collect();
  let noun = if unset.len() == 1 { "list" } else { "lists" };
  format!("the {} {noun}", labels.join(" and "))
}

/// The reason the `status-reread` check blocks with: the receipt time of the turn's input at `last`, the opening of the
/// text the prompt renders for it, and the item count of each list left unset.
fn reread_reason(input: &TurnInput, last: usize, unset: &[StatusList]) -> String {
  let event = &input.turn[last];
  let received = event[RECEIVED_AT_FIELD].as_str().unwrap_or_default();
  let text = input_text(event, input.last_input_provenance.as_deref());
  let opening = reply::message_opening(&text);
  let counts: Vec<String> = unset
    .iter()
    .map(|list| {
      let noun = if list.items.len() == 1 { "item" } else { "items" };
      format!("{} holds {} {noun}", list.label, list.items.len())
    })
    .collect();
  let stands = if unset.len() == 1 { "as it stands" } else { "as they stand" };
  format!(
    "Session status reminder: the session status was last set or confirmed 24 hours ago or longer. Your last turn \
     received an input at {received}, which begins \"{opening}\", and {}. \
     Run `charliebot web status show`, then run `charliebot web status set` with {} {stands} after that input.",
    counts.join(" and "),
    list_names(unset),
  )
}

/// The notice of a `status-reread` second miss: the lists the turn left unset, each with its items as stored.
fn left_items_notice(unset: &[StatusList]) -> String {
  let left: Vec<String> = unset
    .iter()
    .map(|list| format!("The {} items left as stored: {}.", list.label, list.items.join("; ")))
    .collect();
  format!(
    "Session status check: your last turn received an input and stored no status set after it that names {}. {}",
    list_names(unset),
    left.join(" ")
  )
}

/// The user messages the turn received that no web reply later than their receipt answers, each with its id, its text
/// and its receipt instant.
fn unanswered_user_messages(turn: &[Value]) -> anyhow::Result<Vec<(String, String, UtcDateTime)>> {
  let events: Vec<ChatEvent> = turn.iter().map(CompactValue::from_value).collect();
  let mut seen = HashSet::new();
  let mut unanswered = Vec::new();
  for receipt in received_receipts(turn)? {
    let Some(input) = events.iter().find(|event| {
      event.get("id").and_then(CompactValue::as_str) == Some(receipt.input_event_id.as_str())
    }) else {
      continue;
    };
    let Some(user_id) = reply::answered_user_id(input) else { continue };
    if reply_order::answered(&receipt, &events, WEB_REPLY)? || !seen.insert(user_id.clone()) {
      continue;
    }
    let text = events
      .iter()
      .find(|event| event.get("id").and_then(CompactValue::as_str) == Some(user_id.as_str()))
      .and_then(|event| event.get("content").and_then(CompactValue::as_str))
      .unwrap_or_default()
      .to_string();
    unanswered.push((user_id, text, receipt.at));
  }
  Ok(unanswered)
}

/// The user messages of the turn that no web reply answers and no async handoff after their receipt covers, each with
/// its id and text.
async fn open_user_messages(
  features: &Arc<FeatureContext>,
  session_id: &str,
  turn: &[Value],
) -> anyhow::Result<Vec<(String, String)>> {
  let mut open = Vec::new();
  for (user_id, text, received_at) in unanswered_user_messages(turn)? {
    if !handoff::has_async_handoff_after(features, session_id, turn, received_at).await? {
      open.push((user_id, text));
    }
  }
  Ok(open)
}

/// Shows the notice `message` for each user message of the turn that no later web reply answers and no post-receipt async
/// handoff covers, then marks the session unread. A message that already holds this notice gets none, so a retried
/// delivery adds nothing; another notice on the same message still shows. A turn with no such message attaches nothing
/// and resolves to `false`: the turn-end runner then records the notice itself, as a notice that admits no input.
pub async fn show_notice(
  features: &Arc<FeatureContext>,
  session_id: &str,
  turn: &[Value],
  message: &str,
) -> anyhow::Result<bool> {
  let open = open_user_messages(features, session_id, turn).await?;
  if open.is_empty() {
    return Ok(false);
  }
  // Only earlier no-reply notices can suppress this notice; the rest of the session history is irrelevant here.
  let notices = reply_history::facts_of_types(features, session_id, &[WEB_REPLY_NOTICE]).await?;
  for (user_id, _) in open {
    if notices.iter().any(|event| {
      event.get("content").and_then(CompactValue::as_str) == Some(message)
        && event
          .get(WEB_REPLY_NOTICE)
          .and_then(|record| record.get(INPUT_EVENT_ID))
          .and_then(CompactValue::as_str)
          == Some(user_id.as_str())
    }) {
      continue;
    }
    features
      .store
      .persist_and_broadcast(
        session_id,
        json!({
          "type": WEB_REPLY_NOTICE,
          "content": message,
          WEB_REPLY_NOTICE: {INPUT_EVENT_ID: user_id},
        }),
      )
      .await?;
  }
  features.store.mark_unread(session_id).await?;
  Ok(true)
}

/// Whether the session's newest run left a close request pending. A request that a
/// later run owns was voided by the wake that started that run, so it does not count.
pub(crate) async fn close_request_pending(
  store: &Arc<Store>,
  session_id: &str,
) -> anyhow::Result<bool> {
  let store = Arc::clone(store);
  let session = session_id.to_string();
  tokio::task::spawn_blocking(move || -> anyhow::Result<bool> {
    let facts = store.facts_of(&session)?;
    let newest = store.newest_run_record_sync(&session)?;
    let newest_run_id = newest.as_ref().map(|run| run.id.as_str());
    let closed: HashSet<Option<&str>> = facts
      .close_events
      .iter()
      .map(|event| event.get(event_types::REQUEST_ID).and_then(CompactValue::as_str))
      .collect();
    Ok(facts.close_requests.iter().any(|request| {
      let request_id = request.get(event_types::REQUEST_ID).and_then(CompactValue::as_str);
      request.get(OWNER_RUN_ID).and_then(CompactValue::as_str) == newest_run_id
        && !closed.contains(&request_id)
    }))
  })
  .await
  .context("the task-tree read stopped")?
}

#[cfg(test)]
mod tests {
  use charliebot_core::event_types::{
    AGENT_MESSAGE, CHILD_REPORT, COLD_READ_CHECK, SCHEDULED_TRIGGER, TASK_DELEGATED,
  };
  use charliebot_store::trigger_files::{self, PendingTrigger, TriggerStatus};
  use charliebot_tasks::task_input_prompt::child_report_text;

  use super::*;
  use crate::test_support::Home;

  fn input(colleague_read_only: bool, exit_code: i64, turn: Vec<Value>) -> TurnInput {
    TurnInput {
      session_id: "web-session".to_string(),
      run_id: "synthetic-run".to_string(),
      colleague_read_only,
      parent_approved: false,
      exit_code,
      continuation_failed: false,
      status: Value::Null,
      status_checked_at: None,
      status_checks: true,
      last_input_provenance: None,
      turn,
    }
  }

  /// The checks as these tests call them: at a fixed moment, on a turn that recorded no status command before it, so
  /// the command is due. `tests/status_daily.rs` holds the cases of a fresh status.
  fn check_web_status(input: &TurnInput) -> CheckResult {
    super::check_web_status(input, UtcDateTime::parse("2026-01-02T00:00:00Z").unwrap())
  }

  fn check_status_reread(input: &TurnInput) -> CheckResult {
    super::check_status_reread(input, UtcDateTime::parse("2026-01-02T00:00:00Z").unwrap())
  }

  /// A user message received at `received_at`.
  fn user(id: &str, text: &str, received_at: &str) -> Value {
    json!({"type": "user", "id": id, "content": text, "timestamp": received_at, "received_at": received_at})
  }

  fn reply_at(id: &str, timestamp: &str) -> Value {
    json!({"type": WEB_REPLY, "id": id, "content": "answer", "timestamp": timestamp})
  }

  fn block_record(name: &str) -> Value {
    json!({"type": TURN_HOOKS, "id": "record-1", "results": [{"name": name, "result": "block", "reason": "r"}]})
  }

  fn text_of(result: &CheckResult) -> &str {
    match result {
      CheckResult::Block(text) | CheckResult::Notice(text) | CheckResult::Fail(text) => text,
      CheckResult::Pass => panic!("the check passed"),
    }
  }

  #[tokio::test]
  async fn an_unanswered_user_message_blocks_once_then_passes_with_the_notice() {
    let home = Home::new();
    let session = home.manager("web", None).await;
    let turn = vec![user("u1", "the question", "2026-01-01T00:00:01Z")];
    let first =
      check_web_reply(&home.features, &input_of(&session, false, 0, turn.clone())).await.unwrap();
    assert!(matches!(first, CheckResult::Block(_)), "{first:?}");
    assert!(text_of(&first).contains("The unanswered message begins: \"the question\"."));

    let mut second_turn = turn;
    second_turn.push(block_record(WEB_REPLY_ENTRY));
    let second =
      check_web_reply(&home.features, &input_of(&session, false, 0, second_turn)).await.unwrap();
    assert_eq!(second, CheckResult::Notice(reply::NOTICE_TEXT.to_string()));
  }

  #[tokio::test]
  async fn a_web_reply_after_the_receipt_answers_the_message() {
    let home = Home::new();
    let session = home.manager("web", None).await;
    let turn = vec![
      user("u1", "the question", "2026-01-01T00:00:01Z"),
      reply_at("r1", "2026-01-01T00:00:05Z"),
    ];
    assert_eq!(
      check_web_reply(&home.features, &input_of(&session, false, 0, turn)).await.unwrap(),
      CheckResult::Pass
    );
  }

  #[tokio::test]
  async fn a_reply_at_the_receipt_instant_does_not_answer_it() {
    let home = Home::new();
    let session = home.manager("web", None).await;
    let turn = vec![
      user("u1", "the question", "2026-01-01T00:00:01Z"),
      reply_at("r1", "2026-01-01T00:00:01Z"),
    ];
    assert!(matches!(
      check_web_reply(&home.features, &input_of(&session, false, 0, turn)).await.unwrap(),
      CheckResult::Block(_)
    ));
  }

  #[test]
  fn a_status_set_or_confirm_passes_the_status_check_and_a_missing_one_blocks_once() {
    let bare = vec![user("u1", "q", "2026-01-01T00:00:01Z")];
    assert!(matches!(check_web_status(&input(false, 0, bare.clone())), CheckResult::Block(_)));

    let mut with_status = bare.clone();
    with_status.push(json!({"type": WEB_STATUS, "id": "s1"}));
    assert_eq!(check_web_status(&input(false, 0, with_status)), CheckResult::Pass);

    let mut with_confirm = bare.clone();
    with_confirm.push(json!({"type": WEB_STATUS_CONFIRMED, "id": "c1"}));
    assert_eq!(check_web_status(&input(false, 0, with_confirm)), CheckResult::Pass);

    let mut second = bare;
    second.push(block_record(WEB_STATUS_ENTRY));
    assert_eq!(check_web_status(&input(false, 0, second)), CheckResult::Pass);
  }

  #[tokio::test]
  async fn a_session_with_status_checks_off_owes_no_status_and_still_owes_its_reply() {
    let home = Home::new();
    let session = home.manager("web", None).await;
    let bare = vec![user("u1", "q", "2026-01-01T00:00:01Z")];
    let off = TurnInput { status_checks: false, ..input_of(&session, false, 0, bare.clone()) };
    assert_eq!(check_web_status(&off), CheckResult::Pass);
    assert_eq!(check_status_reread(&off), CheckResult::Pass);
    assert!(matches!(check_web_reply(&home.features, &off).await.unwrap(), CheckResult::Block(_)));
  }

  #[tokio::test]
  async fn a_failed_continuation_misses_both_checks_again_and_never_passes() {
    let home = Home::new();
    let session = home.manager("web", None).await;
    let mut turn = vec![user("u1", "q", "2026-01-01T00:00:01Z")];
    turn.push(block_record(WEB_REPLY_ENTRY));
    turn.push(block_record(WEB_STATUS_ENTRY));
    let text =
      text_of(&check_web_status(&failed_continuation_of(&session, turn.clone()))).to_string();
    assert_eq!(text, FAILED_CONTINUATION_STATUS_NOTICE);
    assert_eq!(
      check_web_reply(&home.features, &failed_continuation_of(&session, turn.clone()))
        .await
        .unwrap(),
      CheckResult::Notice(reply::NOTICE_TEXT.to_string())
    );

    // A failed continuation that set its status before it ended still passes the status check.
    turn.push(json!({"type": WEB_STATUS, "id": "s1"}));
    assert_eq!(check_web_status(&failed_continuation_of(&session, turn)), CheckResult::Pass);
  }

  #[tokio::test]
  async fn the_checks_pass_for_a_failed_turn_and_a_close_request() {
    let home = Home::new();
    let session = home.manager("web", None).await;
    let unanswered = vec![user("u1", "q", "2026-01-01T00:00:01Z")];
    assert_eq!(
      check_web_reply(&home.features, &input_of(&session, false, 1, unanswered.clone()))
        .await
        .unwrap(),
      CheckResult::Pass
    );

    let mut closing = unanswered;
    closing.push(json!({"type": TASK_CLOSE_REQUESTED, "id": "close-1"}));
    assert_eq!(
      check_web_reply(&home.features, &input_of(&session, false, 0, closing.clone()))
        .await
        .unwrap(),
      CheckResult::Pass
    );
    assert_eq!(check_web_status(&input_of(&session, false, 0, closing)), CheckResult::Pass);
  }

  /// A read-only turn is judged by every web write-side check as the operator's turn is: its reply and its status are
  /// writes to the operator's page, which the gate admits.
  #[tokio::test]
  async fn a_read_only_turn_is_judged_by_every_web_write_check() {
    let home = Home::new();
    let session = home.manager("web", None).await;
    let turn = vec![user("u1", "q", "2026-01-01T00:00:01Z")];
    let status = json!({"goal": "g", "waiting": [{"text": "an answer", "context": "c"}]});
    let mut read_only = input_of(&session, true, 0, turn.clone());
    read_only.status = status.clone();
    let mut operator = input_of(&session, false, 0, turn);
    operator.status = status;
    assert!(matches!(
      check_web_reply(&home.features, &read_only).await.unwrap(),
      CheckResult::Block(_)
    ));
    assert!(matches!(check_web_status(&read_only), CheckResult::Block(_)));
    assert!(matches!(check_status_reread(&read_only), CheckResult::Block(_)));
    assert_eq!(
      check_web_reply(&home.features, &read_only).await.unwrap(),
      check_web_reply(&home.features, &operator).await.unwrap()
    );
  }

  /// The input of a turn of `session`, so the reads of the turn-end check reach that session's triggers and children.
  fn input_of(
    session: &str,
    colleague_read_only: bool,
    exit_code: i64,
    turn: Vec<Value>,
  ) -> TurnInput {
    TurnInput { session_id: session.to_string(), ..input(colleague_read_only, exit_code, turn) }
  }

  /// The input of a turn of `session` that is the failed continuation of a block.
  fn failed_continuation_of(session: &str, turn: Vec<Value>) -> TurnInput {
    TurnInput { continuation_failed: true, ..input_of(session, false, 1, turn) }
  }

  /// A `task_delegated` event stamped `timestamp`, as `charliebot delegate` writes it into the turn.
  fn delegated(timestamp: &str) -> Value {
    json!({"type": TASK_DELEGATED, "id": "d1", "timestamp": timestamp})
  }

  /// Arms a pending trigger of `session` created at `created_at`.
  fn arm_trigger(home: &Home, session: &str, created_at: &str) {
    let at = UtcDateTime::parse(created_at).unwrap();
    let trigger = PendingTrigger {
      delegate: None,
      delegate_claimed_at: None,
      id: "trigger-1".to_string(),
      session_id: session.to_string(),
      fire_at: at,
      message: "wake".to_string(),
      created_at: at,
      status: TriggerStatus::Pending,
      fired_at: None,
      watch_targets: Vec::new(),
      fire_reason: None,
      renewed_at: Vec::new(),
    };
    trigger_files::write_trigger(&home.features.store.session_dir(session), &trigger).unwrap();
  }

  #[tokio::test]
  async fn a_delegation_after_the_receipt_hands_the_message_off() {
    let home = Home::new();
    let session = home.manager("delegating", None).await;
    let turn =
      vec![user("u1", "the question", "2026-01-01T00:00:01Z"), delegated("2026-01-01T00:00:05Z")];
    assert_eq!(
      check_web_reply(&home.features, &input_of(&session, false, 0, turn)).await.unwrap(),
      CheckResult::Pass
    );
  }

  #[tokio::test]
  async fn a_trigger_armed_after_the_receipt_hands_the_message_off() {
    let home = Home::new();
    let session = home.manager("triggering", None).await;
    arm_trigger(&home, &session, "2026-01-01T00:00:05Z");
    let turn = vec![user("u1", "the question", "2026-01-01T00:00:01Z")];
    assert_eq!(
      check_web_reply(&home.features, &input_of(&session, false, 0, turn)).await.unwrap(),
      CheckResult::Pass
    );
  }

  #[tokio::test]
  async fn an_open_child_created_after_the_receipt_hands_the_message_off() {
    let home = Home::new();
    let session = home.manager("parent", None).await;
    home.child(&session, "helper").await;
    let turn = vec![user("u1", "the question", "2000-01-01T00:00:01Z")];
    assert_eq!(
      check_web_reply(&home.features, &input_of(&session, false, 0, turn)).await.unwrap(),
      CheckResult::Pass
    );
  }

  #[tokio::test]
  async fn a_trigger_and_a_child_that_predate_the_receipt_do_not_hand_it_off() {
    let home = Home::new();
    let session = home.manager("predating", None).await;
    arm_trigger(&home, &session, "2025-12-31T00:00:00Z");
    let turn = vec![user("u1", "the question", "2026-01-01T00:00:01Z")];
    assert!(matches!(
      check_web_reply(&home.features, &input_of(&session, false, 0, turn)).await.unwrap(),
      CheckResult::Block(_)
    ));

    home.child(&session, "helper").await;
    let turn = vec![user("u1", "the question", "2100-01-01T00:00:01Z")];
    assert!(matches!(
      check_web_reply(&home.features, &input_of(&session, false, 0, turn)).await.unwrap(),
      CheckResult::Block(_)
    ));
  }

  /// A second message that arrives after the turn's delegation keeps its own reply owed.
  #[tokio::test]
  async fn a_mid_turn_message_after_a_delegation_still_owes_its_reply() {
    let home = Home::new();
    let session = home.manager("mid-turn", None).await;
    let turn = vec![
      user("u1", "the first question", "2026-01-01T00:00:01Z"),
      delegated("2026-01-01T00:00:05Z"),
      user("u2", "the second question", "2026-01-01T00:00:10Z"),
    ];
    let result =
      check_web_reply(&home.features, &input_of(&session, false, 0, turn)).await.unwrap();
    assert!(matches!(result, CheckResult::Block(_)), "{result:?}");
    assert!(text_of(&result).contains("the second question"), "{result:?}");
    assert!(!text_of(&result).contains("the first question"), "{result:?}");
  }

  /// A thread summon alone is no unanswered web message, so it never blocks the web-reply check.
  #[tokio::test]
  async fn a_thread_summon_alone_never_blocks_the_web_reply_check() {
    let home = Home::new();
    let session = home.manager("web", None).await;
    let summon = json!({
      "type": "agent_message",
      "id": "s1",
      "content": "a question from the thread",
      "slack": {"channel_id": "C1", "thread_ts": "1.0", "mention_ts": "1.1"},
      "received_at": "2026-01-01T00:00:01Z",
    });
    assert_eq!(
      check_web_reply(&home.features, &input_of(&session, false, 0, vec![summon])).await.unwrap(),
      CheckResult::Pass
    );
  }

  /// A parent-approved session's legacy Waiting on you list is exempt: an input turn that holds only that list passes
  /// with or without a set. Its status set refuses a non-empty Waiting on you list, so the reminder could not ask for
  /// one.
  #[test]
  fn a_parent_approved_session_passes_status_reread_for_an_input_turn() {
    let legacy = json!({"goal": "g", "waiting": [{"text": "legacy item", "context": "c"}]});
    let received = vec![user("u1", "q", "2026-01-01T00:00:01Z")];

    let no_set = TurnInput {
      parent_approved: true,
      status: legacy.clone(),
      ..input(false, 0, received.clone())
    };
    assert_eq!(check_status_reread(&no_set), CheckResult::Pass);

    let mut cleared = received.clone();
    cleared.push(json!({"type": WEB_STATUS, "id": "s1", "web_status_changed": ["waiting"]}));
    let empty_list = TurnInput {
      parent_approved: true,
      status: json!({"goal": "g", "waiting": []}),
      ..input(false, 0, cleared)
    };
    assert_eq!(check_status_reread(&empty_list), CheckResult::Pass);
  }

  /// A user-approved session blocks `status-reread` on the same input turn with the reminder, then notices the item it
  /// left as stored.
  #[test]
  fn a_user_approved_session_blocks_status_reread_then_notices_the_left_items() {
    let legacy = json!({"goal": "g", "waiting": [{"text": "legacy item", "context": "c"}]});
    let received = vec![user("u1", "q", "2026-01-01T00:00:01Z")];

    let blocked = TurnInput { status: legacy.clone(), ..input(false, 0, received.clone()) };
    let CheckResult::Block(reason) = check_status_reread(&blocked) else {
      panic!("the reminder blocks")
    };
    assert!(
      reason.starts_with("Session status reminder:") && reason.contains("holds 1 item"),
      "{reason}"
    );

    let mut second = received;
    second.push(block_record(STATUS_REREAD_ENTRY));
    let noticed = TurnInput { status: legacy, ..input(false, 0, second) };
    let CheckResult::Notice(notice) = check_status_reread(&noticed) else {
      panic!("the second miss notices")
    };
    assert!(notice.contains("legacy item"), "{notice}");
  }

  /// A set that names `changed` in its changed fields.
  fn status_set(changed: &[&str]) -> Value {
    json!({"type": WEB_STATUS, "id": "s1", "web_status_changed": changed})
  }

  /// The stored status of a session whose Waiting on you list holds `waiting` and whose Remaining list holds
  /// `remaining`.
  fn stored_lists(waiting: &[&str], remaining: &[&str]) -> Value {
    let items: Vec<Value> =
      waiting.iter().map(|text| json!({"text": text, "context": "c"})).collect();
    json!({"goal": "g", "waiting": items, "remaining": remaining})
  }

  /// The turn of a user message received at 00:00:01 followed by `after`.
  fn input_turn(after: Vec<Value>) -> Vec<Value> {
    let mut turn = vec![user("u1", "q", "2026-01-01T00:00:01Z")];
    turn.extend(after);
    turn
  }

  #[test]
  fn an_input_turn_with_remaining_needs_a_set_that_names_remaining_after_the_input() {
    let status = stored_lists(&[], &["Land the list"]);
    let turn = |after: Vec<Value>| TurnInput {
      status: status.clone(),
      ..input(false, 0, input_turn(after))
    };

    // A confirm alone blocks with the reason naming Remaining; the second miss notices the list left.
    let confirm = json!({"type": WEB_STATUS_CONFIRMED, "id": "c1"});
    let CheckResult::Block(reason) = check_status_reread(&turn(vec![confirm.clone()])) else {
      panic!("the confirm blocks")
    };
    assert!(
      reason.contains("Remaining holds 1 item") && reason.contains("the Remaining list"),
      "{reason}"
    );
    let mut second = input_turn(vec![confirm]);
    second.push(block_record(STATUS_REREAD_ENTRY));
    let noticed = TurnInput { status: status.clone(), ..input(false, 0, second) };
    let CheckResult::Notice(notice) = check_status_reread(&noticed) else {
      panic!("the second miss notices")
    };
    assert!(notice.contains("The Remaining items left as stored: Land the list."), "{notice}");

    // A set that names Remaining after the input passes.
    assert_eq!(check_status_reread(&turn(vec![status_set(&["remaining"])])), CheckResult::Pass);

    // A set that names only Now blocks.
    assert!(matches!(
      check_status_reread(&turn(vec![status_set(&["now"])])),
      CheckResult::Block(_)
    ));

    // An exit-3 set prints its cold read and stores nothing: only the record of that read follows the input.
    let record = json!({"type": COLD_READ_CHECK, "id": "k1", "name": "remaining"});
    assert!(matches!(check_status_reread(&turn(vec![record.clone()])), CheckResult::Block(_)));
    assert_eq!(
      check_status_reread(&turn(vec![record, status_set(&["remaining"])])),
      CheckResult::Pass
    );
  }

  #[test]
  fn a_parent_approved_session_exempts_only_its_legacy_waiting_list() {
    let status = stored_lists(&["legacy item"], &["Land the list"]);
    let turn = |after: Vec<Value>| TurnInput {
      parent_approved: true,
      status: status.clone(),
      ..input(false, 0, input_turn(after))
    };

    assert_eq!(check_status_reread(&turn(vec![status_set(&["remaining"])])), CheckResult::Pass);
    let confirm = json!({"type": WEB_STATUS_CONFIRMED, "id": "c1"});
    let CheckResult::Block(reason) = check_status_reread(&turn(vec![confirm])) else {
      panic!("the confirm blocks")
    };
    assert!(reason.contains("Remaining holds 1 item"), "{reason}");
    assert!(!reason.contains("Waiting on you"), "{reason}");
  }

  #[test]
  fn an_input_turn_with_both_lists_names_each_list_its_set_leaves_out() {
    let status = stored_lists(&["Choose the title"], &["Land the list"]);
    let turn = |after: Vec<Value>| TurnInput {
      status: status.clone(),
      ..input(false, 0, input_turn(after))
    };

    let CheckResult::Block(reason) = check_status_reread(&turn(vec![status_set(&["waiting"])]))
    else {
      panic!("the set without Remaining blocks")
    };
    assert!(
      reason.contains("Remaining holds 1 item") && !reason.contains("Waiting on you holds"),
      "{reason}"
    );

    let confirm = json!({"type": WEB_STATUS_CONFIRMED, "id": "c1"});
    let CheckResult::Block(reason) = check_status_reread(&turn(vec![confirm])) else {
      panic!("the confirm blocks")
    };
    assert!(reason.contains("Waiting on you holds 1 item and Remaining holds 1 item"), "{reason}");

    assert_eq!(
      check_status_reread(&turn(vec![status_set(&["waiting", "remaining"])])),
      CheckResult::Pass
    );
  }

  /// An agent message that the turn received at 00:00:01.
  fn agent_message_input() -> Value {
    json!({"type": AGENT_MESSAGE, "id": "m1", "content": "a question", "received_at": "2026-01-01T00:00:01Z"})
  }

  /// An external-thread user input admitted as an agent message from the destination session.
  fn external_thread_input() -> Value {
    json!({
      "type": AGENT_MESSAGE,
      "id": "m2",
      "content": "a thread question",
      "received_at": "2026-01-01T00:00:01Z",
      "from_session": "web-session",
      "from_session_name": "Slack",
      "slack": {"channel_id": "C1", "thread_ts": "1.0", "mention_ts": "1.1"},
    })
  }

  /// A scheduled trigger that the turn received at 00:00:01.
  fn scheduled_trigger_input() -> Value {
    json!({"type": SCHEDULED_TRIGGER, "id": "t1", "content": "Nightly sweep", "received_at": "2026-01-01T00:00:01Z"})
  }

  /// Every input kind owes a set that names Remaining after it: a confirm blocks, and such a set passes.
  #[test]
  fn every_input_kind_needs_a_set_that_names_remaining_after_it() {
    let status = stored_lists(&[], &["Land the list"]);
    let confirm = json!({"type": WEB_STATUS_CONFIRMED, "id": "c1"});
    let inputs = [
      user("u1", "q", "2026-01-01T00:00:01Z"),
      external_thread_input(),
      child_report("child-1", "2026-01-01T00:00:01Z"),
      agent_message_input(),
      scheduled_trigger_input(),
    ];
    for event in inputs {
      let confirmed = TurnInput {
        status: status.clone(),
        ..input(false, 0, vec![event.clone(), confirm.clone()])
      };
      let CheckResult::Block(reason) = check_status_reread(&confirmed) else {
        panic!("the confirm blocks: {event}")
      };
      assert!(reason.contains("Remaining holds 1 item"), "{event}: {reason}");

      let named = vec![event.clone(), status_set(&["remaining"])];
      let set = TurnInput { status: status.clone(), ..input(false, 0, named) };
      assert_eq!(check_status_reread(&set), CheckResult::Pass, "{event}");
    }
  }

  /// The Waiting on you requirement still applies to an agent-message turn that also holds Remaining items.
  #[test]
  fn an_agent_message_only_turn_still_needs_waiting_on_you() {
    let waiting = stored_lists(&["Choose the title"], &["Land the list"]);
    let confirm = json!({"type": WEB_STATUS_CONFIRMED, "id": "c1"});
    let turn =
      TurnInput { status: waiting, ..input(false, 0, vec![agent_message_input(), confirm]) };
    let CheckResult::Block(reason) = check_status_reread(&turn) else {
      panic!("the confirm blocks")
    };
    assert!(reason.contains("Waiting on you holds 1 item"), "{reason}");
  }

  #[test]
  fn a_turn_without_an_input_passes_with_a_remaining_list() {
    let status = stored_lists(&[], &["Land the list"]);
    let no_input = TurnInput {
      status,
      ..input(false, 0, vec![json!({"type": WEB_STATUS_CONFIRMED, "id": "c1"})])
    };
    assert_eq!(check_status_reread(&no_input), CheckResult::Pass);
  }

  /// The report that task `child_id` delivers to its parent, received at `received_at`.
  fn child_report(child_id: &str, received_at: &str) -> Value {
    json!({
      "type": CHILD_REPORT,
      "id": "report-1",
      "child_session_id": child_id,
      "outcome": "completed",
      "summary": "Run completed",
      "received_at": received_at,
    })
  }

  #[test]
  fn a_status_reminder_quotes_a_child_report_as_the_prompt_renders_it() {
    let report = child_report("child-1", "2026-01-01T00:00:01Z");
    for provenance in [None, Some("clone of parent-1")] {
      let turn = TurnInput {
        status: json!({"waiting": [{"text": "Review the draft"}]}),
        last_input_provenance: provenance.map(str::to_string),
        turn: vec![report.clone()],
        ..input(false, 0, Vec::new())
      };
      let opening = reply::message_opening(&child_report_text(&report, provenance));
      let CheckResult::Block(reason) = check_status_reread(&turn) else {
        panic!("the reminder blocks")
      };
      assert!(reason.contains(&format!("begins \"{opening}\"")), "{reason}");
      assert!(!reason.contains("begins \"\""), "{reason}");
    }
  }

  #[test]
  fn a_status_reminder_quotes_a_user_message_and_a_scheduled_trigger_by_their_content() {
    let trigger = json!({
      "type": SCHEDULED_TRIGGER, "id": "t1", "content": "Nightly sweep", "received_at": "2026-01-01T00:00:01Z",
    });
    let cases = [
      (user("u1", "the question", "2026-01-01T00:00:01Z"), "the question"),
      (trigger, "Nightly sweep"),
    ];
    for (event, content) in cases {
      let turn = TurnInput {
        status: json!({"waiting": [{"text": "Review the draft"}]}),
        turn: vec![event],
        ..input(false, 0, Vec::new())
      };
      let CheckResult::Block(reason) = check_status_reread(&turn) else {
        panic!("the reminder blocks")
      };
      assert!(reason.contains(&format!("begins \"{content}\"")), "{reason}");
    }
  }

  #[tokio::test]
  async fn a_notice_attaches_to_an_unanswered_message_or_reports_that_none_is_there() {
    let home = Home::new();
    let session_id = home.manager("session", None).await;
    let turn = vec![user("u1", "the question", "2026-01-01T00:00:01Z")];

    assert!(show_notice(&home.features, &session_id, &turn, "no reply").await.unwrap());
    assert_eq!(
      home.events(&session_id).iter().filter(|event| event["type"] == WEB_REPLY_NOTICE).count(),
      1
    );

    // A turn without an unanswered user message attaches nothing, so the runner records the notice itself.
    assert!(!show_notice(&home.features, &session_id, &[], "no reply").await.unwrap());
    assert_eq!(
      home.events(&session_id).iter().filter(|event| event["type"] == WEB_REPLY_NOTICE).count(),
      1
    );
  }
}

#[cfg(test)]
#[path = "audit_waited_tests.rs"]
mod waited_tests;
