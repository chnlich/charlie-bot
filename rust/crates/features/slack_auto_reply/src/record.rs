//! The one derivation of the auto-reply list: each decided burst's state, read from one session's log. One row stands
//! for one decided burst, keyed by the channel and the last message the decision covered — the key the handler's log
//! gives the record and that a seen mark carries — so bursts of one thread keep their own rows. Nothing else stores a
//! message's state; a later handler that writes records reuses this function to decide a message's group.

use std::collections::{BTreeMap, HashSet};

use anyhow::{Context, bail};
use charliebot_cli_common::draft::{DRAFT_ID, REPLY_TO};
use charliebot_core::auto_reply_row::RowReason;
use charliebot_core::event_types;
use charliebot_core::reply_to::{Kind, Place, ReplyTo, from_stored};
use charliebot_services::draft::DraftFailureOutcome;
use serde::Deserialize;
use serde_json::Value;

/// The key of one decided burst: its channel and the Slack time of the last message the decision covered. Two bursts
/// of one thread have different keys, so an action on one row never reaches another row of that thread. The Done route
/// takes it as its body.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MessageKey {
  pub channel: String,
  pub ts: String,
}

/// The state of a message on the list. The variants sort in the list's order, and those up to `Undecided` need the
/// operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum State {
  /// The AI holds the question for the operator.
  NeedsOperator,
  /// The message is sensitive, so the AI sent no reply.
  Sensitive,
  /// The message came from outside, so the AI sent no reply.
  External,
  /// No reply could be written for the message within an hour, so the operator answers it.
  Undecided,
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
  /// Whether a send of this draft ever ended without a known result, so that Slack may hold the message. A later
  /// refusal does not clear it.
  pub may_be_out: bool,
  /// The Slack thread the draft's reply posts into, from the draft's `target`: the `ts` of the thread parent. `None`
  /// for a top-level post or a DM.
  pub thread: Option<String>,
}

/// One decided burst's row: the asking message the record names, with the burst's derived state.
#[derive(Debug, Clone, PartialEq)]
pub struct Message {
  pub key: MessageKey,
  /// The record's own Slack time: the thread parent's for a thread burst, else `key.ts`. The row's Slack link, and a
  /// correction whose draft names no thread, lead there: a reply's time names no conversation.
  pub record_ts: String,
  pub asker: String,
  pub text: String,
  pub place: Place,
  pub sources: Vec<String>,
  pub state: State,
  pub draft: Option<Draft>,
  /// Whether the operator marked the message done: an `auto_reply_seen` under the row's key.
  pub handled: bool,
  /// The Slack timestamp as seconds since the epoch, which orders the messages and dates them.
  pub slack_ts: f64,
}

impl Message {
  /// Whether the operator must still look at this message: it needs the operator and no `auto_reply_seen` marks it.
  pub fn is_unhandled_needs_you(&self) -> bool {
    self.state <= State::Undecided && !self.handled
  }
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

/// The latest among the Slack times of the messages a record's decision covered, in seconds and as stored: the burst's
/// last message, which keys the record's row. The handler keys the record's Done mark by that message, so a later burst
/// in the same thread has a mark of its own.
fn last_covered(covered: &[String]) -> anyhow::Result<(f64, String)> {
  let mut latest = None;
  for ts in covered {
    let secs = ts
      .parse::<f64>()
      .with_context(|| format!("a covered message {ts} has no Slack timestamp"))?;
    if latest.is_none_or(|(best, _)| secs > best) {
      latest = Some((secs, ts));
    }
  }
  latest.map(|(secs, ts)| (secs, ts.clone())).context("a record covers no message")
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
/// `sensitive`, `external`, `undecided`), drafts to send, answered, and no reply. Each state lists its newest message first.
/// Each decided burst appears once, with the state of its last record; a record keys its burst by the channel and the
/// last message it covered, so a later record of the same burst replaces the earlier one and a later burst of the same
/// thread keeps its own row. A seen mark reads as the handler's log reads it: it closes the row whose key it names.
pub fn derive(events: &[Value]) -> anyhow::Result<Vec<Message>> {
  let mut sent = HashSet::new();
  let mut withdrawn = HashSet::new();
  let mut may_be_out = HashSet::new();
  let mut seen = HashSet::new();
  let mut current: BTreeMap<MessageKey, Message> = BTreeMap::new();
  for event in events {
    match event_type(event) {
      event_types::DRAFT_REGISTERED => {
        let Some(reply_to) = event.get(REPLY_TO).filter(|value| !value.is_null()) else {
          continue;
        };
        let reply_to: ReplyTo =
          from_stored(reply_to).context("a draft_registered event carries a malformed reply_to")?;
        let (slack_ts, ts) = last_covered(&reply_to.covered)?;
        let key = MessageKey { channel: reply_to.channel, ts };
        let message = Message {
          key: key.clone(),
          record_ts: reply_to.ts,
          asker: reply_to.asker,
          text: reply_to.text,
          place: reply_to.place,
          sources: reply_to.sources,
          state: match reply_to.kind {
            Kind::NeedsOperator => State::NeedsOperator,
            Kind::Answer => State::DraftToSend,
          },
          draft: Some(Draft {
            draft_id: text_field(event, DRAFT_ID)?.to_string(),
            body: text_field(event, "body")?.to_string(),
            may_be_out: false,
            thread: draft_thread(event)?,
          }),
          handled: false,
          slack_ts,
        };
        current.insert(key, message);
      }
      event_types::AUTO_REPLY_SKIPPED => {
        let covered =
          event.get("covered").context("an auto_reply_skipped event has no covered list")?;
        let covered = Vec::deserialize(covered)
          .context("an auto_reply_skipped event has a malformed covered list")?;
        let (slack_ts, ts) = last_covered(&covered)?;
        let key = MessageKey { channel: text_field(event, "channel")?.to_string(), ts };
        let reason = text_field(event, "reason")?;
        let message = Message {
          key: key.clone(),
          record_ts: text_field(event, "ts")?.to_string(),
          asker: text_field(event, "asker")?.to_string(),
          text: text_field(event, "text")?.to_string(),
          place: Place::deserialize(event.get("place").unwrap_or(&Value::Null))
            .context("an auto_reply_skipped event has no valid place")?,
          sources: Vec::new(),
          state: match RowReason::from_stored(reason) {
            Some(RowReason::Sensitive) => State::Sensitive,
            Some(RowReason::External) => State::External,
            Some(RowReason::Undecided) => State::Undecided,
            Some(RowReason::NoReply) => State::NoReply,
            None => bail!("auto_reply_skipped names an unknown reason: {reason}"),
          },
          draft: None,
          handled: false,
          slack_ts,
        };
        current.insert(key, message);
      }
      event_types::DRAFT_SENT => {
        sent.insert(text_field(event, DRAFT_ID)?);
      }
      event_types::DRAFT_FAILED => {
        if text_field(event, "outcome")? == DraftFailureOutcome::Unknown.as_str() {
          may_be_out.insert(text_field(event, DRAFT_ID)?);
        }
      }
      event_types::DRAFT_WITHDRAWN => {
        withdrawn.insert(text_field(event, DRAFT_ID)?);
      }
      event_types::AUTO_REPLY_SEEN => {
        seen.insert((text_field(event, "channel")?, text_field(event, "ts")?));
      }
      _ => {}
    }
  }
  let mut messages: Vec<Message> = current.into_values().collect();
  for message in &mut messages {
    message.handled = seen.contains(&(message.key.channel.as_str(), message.key.ts.as_str()));
    let Some(draft) = &mut message.draft else { continue };
    let draft_id = draft.draft_id.as_str();
    draft.may_be_out = may_be_out.contains(draft_id);
    let is_withdrawn = withdrawn.contains(draft_id);
    if message.state == State::DraftToSend {
      if sent.contains(draft_id) {
        message.state = State::Answered;
      } else if is_withdrawn {
        message.state = State::NoReply;
      }
    }
    if is_withdrawn {
      message.draft = None;
    }
  }
  messages.sort_by(|a, b| a.state.cmp(&b.state).then_with(|| b.slack_ts.total_cmp(&a.slack_ts)));
  Ok(messages)
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::*;
  use crate::fixtures::{draft, failed, in_thread, seen, sent, skipped};

  /// The list as text: each row's last message, its state, and what else the row carries.
  fn listed(events: &[Value]) -> Vec<String> {
    let row = |message: Message| {
      let mut row = format!("{} {:?}", message.key.ts, message.state);
      if let Some(draft) = message.draft {
        row += &format!(" {}", draft.draft_id);
        row += if draft.may_be_out { " may be out" } else { "" };
        row += &draft.thread.map(|thread| format!(" in {thread}")).unwrap_or_default();
      }
      row + if message.handled { " done" } else { "" }
    };
    derive(events).unwrap().into_iter().map(row).collect()
  }

  #[test]
  fn each_burst_is_one_row_with_the_state_of_its_last_record() {
    let held = || in_thread(draft("d1", "needs_operator", &["1000.5"]));
    let answer = || draft("d1", "answer", &["1000.1"]);
    let withdrawn = json!({"type": event_types::DRAFT_WITHDRAWN, "draft_id": "d1"});
    let ordinary =
      json!({"type": event_types::DRAFT_REGISTERED, "draft_id": "d1", "reply_to": null});
    let cases: [(&str, Vec<Value>, &[&str]); 11] = [
      (
        "the groups in order, the newest message first",
        vec![
          draft("d1", "answer", &["1000.1"]),
          sent("d1"),
          draft("d2", "needs_operator", &["1000.2"]),
          skipped("external", &["1000.3"]),
          skipped("sensitive", &["1000.4"]),
          skipped("no_reply", &["1000.5"]),
          skipped("undecided", &["1000.8"]),
          draft("d3", "answer", &["1000.6"]),
          draft("d4", "needs_operator", &["1000.7"]),
          sent("d4"),
        ],
        &[
          "1000.7 NeedsOperator d4",
          "1000.2 NeedsOperator d2",
          "1000.4 Sensitive",
          "1000.3 External",
          "1000.8 Undecided",
          "1000.6 DraftToSend d3",
          "1000.1 Answered d1",
          "1000.5 NoReply",
        ],
      ),
      ("a draft that answers no message", vec![ordinary], &[]),
      (
        "a draft after a skip of the same burst",
        vec![skipped("no_reply", &["1000.1"]), answer(), sent("d1")],
        &["1000.1 Answered d1"],
      ),
      (
        "a skip after a draft of the same burst",
        vec![answer(), sent("d1"), skipped("no_reply", &["1000.1"])],
        &["1000.1 NoReply"],
      ),
      (
        "a burst of several messages is keyed by its last",
        vec![draft("d1", "answer", &["1000.3", "1000.1"])],
        &["1000.3 DraftToSend d1"],
      ),
      (
        "a later burst of a thread leaves the open row",
        vec![held(), sent("d1"), in_thread(skipped("no_reply", &["1000.9"]))],
        &["1000.5 NeedsOperator d1 in 1000.0", "1000.9 NoReply"],
      ),
      (
        "a mark closes the burst it names, and the thread parent's time names none",
        vec![held(), in_thread(skipped("sensitive", &["1000.9"])), seen("1000.0"), seen("1000.9")],
        &["1000.5 NeedsOperator d1 in 1000.0", "1000.9 Sensitive done"],
      ),
      ("a withdrawn draft", vec![answer(), withdrawn], &["1000.1 NoReply"]),
      (
        "a refused send posted nothing",
        vec![answer(), failed("d1", "rejected")],
        &["1000.1 DraftToSend d1"],
      ),
      (
        "a later refusal says nothing about the send with an unknown result",
        vec![answer(), failed("d1", "unknown"), failed("d1", "rejected")],
        &["1000.1 DraftToSend d1 may be out"],
      ),
      (
        "a send that worked after one with an unknown result",
        vec![answer(), failed("d1", "unknown"), sent("d1")],
        &["1000.1 Answered d1 may be out"],
      ),
    ];
    for (name, events, rows) in cases {
      assert_eq!(listed(&events), rows, "{name}");
    }
  }

  #[test]
  fn an_unknown_skip_reason_fails_the_derivation() {
    let error = derive(&[skipped("bored", &["1000.1"])]).unwrap_err();
    assert!(error.to_string().contains("unknown reason: bored"), "{error:#}");
  }
}
