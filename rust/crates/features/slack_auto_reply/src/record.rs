//! The one derivation of the auto-reply list: each Slack message to the operator with its state, read from one session's
//! log. Nothing else stores a message's state; a later handler that writes records reuses this function to decide a
//! message's group.

use std::collections::{BTreeMap, HashSet};

use anyhow::{Context, bail};
use charliebot_cli_common::draft::{DRAFT_ID, REPLY_TO};
use charliebot_core::auto_reply_row::RowReason;
use charliebot_core::event_types;
use charliebot_core::reply_to::{Kind, Place, ReplyTo, from_stored};
use serde_json::Value;

/// The key of one asking message: its channel and its Slack timestamp.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MessageKey {
  pub channel: String,
  pub ts: String,
}

/// Why a message needs the operator. The variants sort in the list's order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum NeedsKind {
  /// The AI holds the question for the operator.
  NeedsOperator,
  /// The message is sensitive, so the AI sent no reply.
  Sensitive,
  /// The message came from outside, so the AI sent no reply.
  External,
  /// No reply could be written for the message within an hour, so the operator answers it.
  Undecided,
}

/// The state of a message on the list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
  NeedsOperator(NeedsKind),
  /// An answer is drafted and no send has gone out.
  DraftToSend,
  /// An answer draft was sent.
  Answered,
  /// No reply is needed.
  NoReply,
}

/// The AI's draft of a message, the last one registered for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Draft {
  pub draft_id: String,
  pub body: String,
  pub sent: bool,
  /// The Slack thread the draft's reply posts into, from the draft's `target`: the `ts` of the thread parent. `None`
  /// for a top-level post or a DM.
  pub thread: Option<String>,
}

/// One message to the operator with its derived state.
#[derive(Debug, Clone, PartialEq)]
pub struct Message {
  pub key: MessageKey,
  pub asker: String,
  pub text: String,
  pub place: Place,
  pub sources: Vec<String>,
  pub state: State,
  pub draft: Option<Draft>,
  /// Whether the operator marked the message done: an `auto_reply_seen` under `mark_ts`.
  pub handled: bool,
  /// The timestamp the row's Done mark is written under: the last message its record's decision covered. A thread row's
  /// `key.ts` is the thread parent, which every burst in the thread shares, so each burst has a mark of its own.
  pub mark_ts: String,
  /// The Slack timestamp as seconds since the epoch, which orders the messages and dates them.
  pub slack_ts: f64,
}

impl Message {
  /// Whether the operator must still look at this message: it needs the operator and no `auto_reply_seen` marks it.
  pub fn is_unhandled_needs_you(&self) -> bool {
    matches!(self.state, State::NeedsOperator(_)) && !self.handled
  }
}

/// A message's latest record: a registered reply draft or a skip, whichever came last in the log.
enum Current {
  Draft { reply_to: ReplyTo, draft_id: String, body: String, thread: Option<String> },
  Skipped { reason: RowReason, asker: String, text: String, place: Place, covered: Vec<String> },
}

impl Current {
  fn covered(&self) -> &[String] {
    match self {
      Current::Draft { reply_to, .. } => &reply_to.covered,
      Current::Skipped { covered, .. } => covered,
    }
  }
}

fn row_reason(name: &str) -> anyhow::Result<RowReason> {
  RowReason::from_stored(name)
    .with_context(|| format!("auto_reply_skipped names an unknown reason: {name}"))
}

fn text_field<'a>(event: &'a Value, field: &str) -> anyhow::Result<&'a str> {
  event
    .get(field)
    .and_then(Value::as_str)
    .with_context(|| format!("a {} event has no text in {field}", event_type(event)))
}

fn event_type(event: &Value) -> &str {
  event.get("type").and_then(Value::as_str).unwrap_or("unknown")
}

/// The Slack times of the messages a skip's decision covered.
fn covered_field(event: &Value) -> anyhow::Result<Vec<String>> {
  let covered = event.get("covered").context("an auto_reply_skipped event has no covered list")?;
  serde_json::from_value(covered.clone())
    .context("an auto_reply_skipped event has a malformed covered list")
}

/// The mark of a record: the latest Slack time among the messages its decision covered. The handler keys the record's
/// Done mark by that message, so a later burst in the same thread has a mark of its own.
fn mark_of(covered: &[String]) -> anyhow::Result<String> {
  let mut latest: Option<(f64, &String)> = None;
  for ts in covered {
    let secs = ts
      .parse::<f64>()
      .with_context(|| format!("a covered message {ts} has no Slack timestamp"))?;
    if latest.is_none_or(|(best, _)| secs > best) {
      latest = Some((secs, ts));
    }
  }
  latest.map(|(_, ts)| ts.clone()).context("a record covers no message")
}

/// The Slack thread a draft's reply posts into, read from the draft's `target`: the `ts` of the thread parent. A target
/// with no `thread` (a top-level post or a DM) gives `None`.
fn draft_thread(event: &Value) -> anyhow::Result<Option<String>> {
  let target = event
    .get("target")
    .and_then(Value::as_object)
    .context("a draft_registered event has no target object")?;
  match target.get("thread") {
    None | Some(Value::Null) => Ok(None),
    Some(Value::String(thread)) => Ok(Some(thread.clone())),
    Some(other) => bail!("a draft_registered event names a thread that is not text: {other}"),
  }
}

/// The messages to the operator in `events`, the log of one session, in list order: needs the operator (`needs_operator`,
/// then `sensitive`, then `external`), drafts to send, answered, and no reply. Each group lists its newest message first.
/// Each message appears once, with the state of its last record.
pub fn derive(events: &[Value]) -> anyhow::Result<Vec<Message>> {
  let mut sent = HashSet::new();
  let mut withdrawn = HashSet::new();
  let mut seen = HashSet::new();
  let mut current: BTreeMap<MessageKey, Current> = BTreeMap::new();
  for event in events {
    match event_type(event) {
      event_types::DRAFT_REGISTERED => {
        let Some(reply_to) = event.get(REPLY_TO).filter(|value| !value.is_null()) else {
          continue;
        };
        let reply_to: ReplyTo =
          from_stored(reply_to).context("a draft_registered event carries a malformed reply_to")?;
        let key = MessageKey { channel: reply_to.channel.clone(), ts: reply_to.ts.clone() };
        let draft_id = text_field(event, DRAFT_ID)?.to_string();
        let body = text_field(event, "body")?.to_string();
        let thread = draft_thread(event)?;
        current.insert(key, Current::Draft { reply_to, draft_id, body, thread });
      }
      event_types::AUTO_REPLY_SKIPPED => {
        let key = MessageKey {
          channel: text_field(event, "channel")?.to_string(),
          ts: text_field(event, "ts")?.to_string(),
        };
        let reason = row_reason(text_field(event, "reason")?)?;
        let place = serde_json::from_value(event.get("place").cloned().unwrap_or(Value::Null))
          .context("an auto_reply_skipped event has no valid place")?;
        let asker = text_field(event, "asker")?.to_string();
        let text = text_field(event, "text")?.to_string();
        let covered = covered_field(event)?;
        current.insert(key, Current::Skipped { reason, asker, text, place, covered });
      }
      event_types::DRAFT_SENT => {
        sent.insert(text_field(event, DRAFT_ID)?.to_string());
      }
      event_types::DRAFT_WITHDRAWN => {
        withdrawn.insert(text_field(event, DRAFT_ID)?.to_string());
      }
      event_types::AUTO_REPLY_SEEN => {
        seen.insert(MessageKey {
          channel: text_field(event, "channel")?.to_string(),
          ts: text_field(event, "ts")?.to_string(),
        });
      }
      _ => {}
    }
  }
  let mut messages = Vec::with_capacity(current.len());
  for (key, record) in current {
    let mark_ts = mark_of(record.covered())?;
    let handled = seen.contains(&MessageKey { channel: key.channel.clone(), ts: mark_ts.clone() });
    let slack_ts = key
      .ts
      .parse::<f64>()
      .with_context(|| format!("message {} has no Slack timestamp", key.ts))?;
    let message = match record {
      Current::Draft { reply_to, draft_id, body, thread } => {
        let was_sent = sent.contains(&draft_id);
        let is_withdrawn = withdrawn.contains(&draft_id);
        let state = match (reply_to.kind, was_sent) {
          (Kind::NeedsOperator, _) => State::NeedsOperator(NeedsKind::NeedsOperator),
          (Kind::Answer, true) => State::Answered,
          (Kind::Answer, false) if is_withdrawn => State::NoReply,
          (Kind::Answer, false) => State::DraftToSend,
        };
        Message {
          key,
          asker: reply_to.asker,
          text: reply_to.text,
          place: reply_to.place,
          sources: reply_to.sources,
          state,
          draft: (!is_withdrawn).then_some(Draft { draft_id, body, sent: was_sent, thread }),
          handled,
          mark_ts,
          slack_ts,
        }
      }
      Current::Skipped { reason, asker, text, place, .. } => {
        let state = match reason {
          RowReason::Sensitive => State::NeedsOperator(NeedsKind::Sensitive),
          RowReason::External => State::NeedsOperator(NeedsKind::External),
          RowReason::Undecided => State::NeedsOperator(NeedsKind::Undecided),
          RowReason::NoReply => State::NoReply,
        };
        Message {
          key,
          asker,
          text,
          place,
          sources: Vec::new(),
          state,
          draft: None,
          handled,
          mark_ts,
          slack_ts,
        }
      }
    };
    messages.push(message);
  }
  messages.sort_by(|a, b| {
    list_rank(a.state).cmp(&list_rank(b.state)).then_with(|| b.slack_ts.total_cmp(&a.slack_ts))
  });
  Ok(messages)
}

/// The position of a state in the list: the group, then the kind within the needs-you group.
fn list_rank(state: State) -> (u8, Option<NeedsKind>) {
  match state {
    State::NeedsOperator(kind) => (0, Some(kind)),
    State::DraftToSend => (1, None),
    State::Answered => (2, None),
    State::NoReply => (3, None),
  }
}

#[cfg(test)]
mod tests {
  use charliebot_core::event_types;
  use serde_json::json;

  use super::*;
  use crate::fixtures::{registered, registered_to, reply_to, seen, sent, skipped};

  fn order(messages: &[Message]) -> Vec<(String, State)> {
    messages.iter().map(|message| (message.key.ts.clone(), message.state)).collect()
  }

  #[test]
  fn each_message_appears_once_in_group_and_kind_order() {
    let events = vec![
      registered("d1", reply_to("1000.1", "answer"), "[AI auto reply] one"),
      sent("d1"),
      registered("d2", reply_to("1000.2", "needs_operator"), "[AI auto reply] held"),
      skipped("1000.3", "external"),
      skipped("1000.4", "sensitive"),
      skipped("1000.5", "no_reply"),
      skipped("1000.8", "undecided"),
      registered("d3", reply_to("1000.6", "answer"), "[AI auto reply] two"),
      registered("d4", reply_to("1000.7", "needs_operator"), "[AI auto reply] held two"),
      sent("d4"),
    ];

    let messages = derive(&events).unwrap();

    assert_eq!(
      order(&messages),
      vec![
        ("1000.7".to_string(), State::NeedsOperator(NeedsKind::NeedsOperator)),
        ("1000.2".to_string(), State::NeedsOperator(NeedsKind::NeedsOperator)),
        ("1000.4".to_string(), State::NeedsOperator(NeedsKind::Sensitive)),
        ("1000.3".to_string(), State::NeedsOperator(NeedsKind::External)),
        ("1000.8".to_string(), State::NeedsOperator(NeedsKind::Undecided)),
        ("1000.6".to_string(), State::DraftToSend),
        ("1000.1".to_string(), State::Answered),
        ("1000.5".to_string(), State::NoReply),
      ]
    );
  }

  #[test]
  fn a_draft_without_reply_to_is_not_a_list_message() {
    let events = vec![json!({
      "type": event_types::DRAFT_REGISTERED, "draft_id": "d1", "body": "an ordinary draft",
      "reply_to": null,
    })];

    assert!(derive(&events).unwrap().is_empty());
  }

  #[test]
  fn the_last_record_of_a_message_decides_its_state() {
    let events = vec![
      registered("d1", reply_to("1000.1", "needs_operator"), "[AI auto reply] held"),
      skipped("1000.1", "no_reply"),
    ];

    let messages = derive(&events).unwrap();

    assert_eq!(order(&messages), vec![("1000.1".to_string(), State::NoReply)]);
  }

  #[test]
  fn seen_marks_a_message_handled_but_keeps_its_group() {
    let events = vec![
      registered("d1", reply_to("1000.1", "needs_operator"), "[AI auto reply] held"),
      seen("1000.1"),
    ];

    let messages = derive(&events).unwrap();

    assert!(messages[0].handled);
    assert_eq!(messages[0].state, State::NeedsOperator(NeedsKind::NeedsOperator));
    assert!(!messages[0].is_unhandled_needs_you());
  }

  #[test]
  fn a_thread_row_is_handled_by_the_mark_of_the_burst_it_lists() {
    let burst = |draft_id: &str, covered: &str, body: &str| {
      registered(
        draft_id,
        json!({
          "channel": "D1", "ts": "1000.0", "asker": "Colleague", "text": "a question",
          "place": "dm", "kind": "answer", "sources": [], "covered": [covered],
        }),
        body,
      )
    };
    let first = burst("d1", "1000.5", "[AI auto reply] first");
    let later = burst("d2", "1000.6", "[AI auto reply] later");
    let listed = |events: Vec<Value>| derive(&events).unwrap().remove(0);

    let parent_mark = listed(vec![first.clone(), later.clone(), seen("1000.0")]);
    assert!(!parent_mark.handled, "a mark under the thread parent is no burst's mark");

    let earlier_mark = listed(vec![first.clone(), later.clone(), seen("1000.5")]);
    assert!(!earlier_mark.handled, "the earlier burst's mark does not mark the listed burst");

    let own_mark = listed(vec![first, later, seen("1000.6")]);
    assert!(own_mark.handled);
    assert_eq!(own_mark.key.ts, "1000.0");
    assert_eq!(own_mark.mark_ts, "1000.6");
  }

  #[test]
  fn a_draft_carries_the_thread_its_target_names() {
    let channel_reply = |ts: &str| {
      json!({
        "channel": "C1", "ts": ts, "asker": "Colleague", "text": "a question",
        "place": "public_channel", "kind": "answer", "sources": [], "covered": [ts],
      })
    };
    let events = vec![
      registered_to(
        "d1",
        channel_reply("1000.5"),
        "[AI auto reply] in the thread",
        json!({"channel": "C1", "thread": "1000.0"}),
      ),
      registered_to(
        "d2",
        channel_reply("2000.5"),
        "[AI auto reply] at the top",
        json!({"channel": "C1", "thread": null}),
      ),
    ];

    let messages = derive(&events).unwrap();
    let thread_of = |ts: &str| {
      let listed = messages.iter().find(|message| message.key.ts == ts);
      let message = listed.expect("the message is listed");
      message.draft.as_ref().expect("the message has a draft").thread.clone()
    };

    assert_eq!(thread_of("1000.5"), Some("1000.0".to_string()));
    assert_eq!(thread_of("2000.5"), None);
  }

  #[test]
  fn an_unknown_skip_reason_fails_the_derivation() {
    let error = derive(&[skipped("1000.1", "bored")]).unwrap_err();

    assert!(error.to_string().contains("unknown reason: bored"), "{error:#}");
  }
}
