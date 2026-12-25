//! The handler's view of its session log, and the three events it writes there: a skipped burst's row, a seen mark and
//! a held mark. The log is the only record of what the handler did; nothing else is stored.

use std::collections::BTreeSet;

use anyhow::{Context, Result, bail};
use charliebot_cli_common::draft::{DRAFT_ID, REPLY_TO};
use charliebot_core::auto_reply_row::RowReason;
use charliebot_core::event_types;
use charliebot_core::reply_to::{Kind, Place, ReplyTo, from_stored};
use charliebot_services::FeatureContext;
use charliebot_store::ChatEvent;
use charliebot_store::compact::CompactValue;
use charliebot_store::control_events::{ACTOR_FIELD, ACTOR_SYSTEM};
use serde_json::{Value, json};
use uuid::Uuid;

use super::super::ts::SlackTs;

/// A burst's key in the log: its channel, and the time of its last message. Each burst has its own key, so the bursts of
/// one thread keep their marks apart. A mark written under the thread parent's time by an earlier build is still read,
/// and it no longer marks a later burst of that thread.
pub type Key = (String, SlackTs);

/// One burst's record: the place it was posted in, the messages its decision covered, and what the record holds.
#[derive(Clone, Debug)]
pub struct Record {
  pub channel: String,
  pub ts: SlackTs,
  pub place: Place,
  pub covered: Vec<SlackTs>,
  pub outcome: Outcome,
}

impl Record {
  /// The burst's last message: the newest of the messages the record covers.
  pub fn last(&self) -> SlackTs {
    *self.covered.iter().max().expect("a record covers at least one message")
  }

  /// The key of the burst this record decided.
  pub fn key(&self) -> Key {
    (self.channel.clone(), self.last())
  }
}

#[derive(Clone, Debug)]
pub enum Outcome {
  Draft { draft_id: String, needs_operator: bool },
  Skipped { reason: String },
}

/// The records of one session, the drafts it sent or saw withdrawn, the rows it marked seen, and the drafts it marked held. `covering`
/// finds the record whose decision covers a message, so an earlier burst keeps its messages covered.
pub struct Log {
  records: Vec<Record>,
  sent: BTreeSet<String>,
  withdrawn: BTreeSet<String>,
  seen: BTreeSet<Key>,
  held: BTreeSet<Key>,
}

impl Log {
  pub fn records(&self) -> impl Iterator<Item = &Record> {
    self.records.iter()
  }

  /// The latest record of `channel` whose decision covered the message at `ts`.
  pub fn covering(&self, channel: &str, ts: SlackTs) -> Option<&Record> {
    self
      .records
      .iter()
      .rev()
      .find(|record| record.channel == channel && record.covered.contains(&ts))
  }

  pub fn is_sent(&self, draft_id: &str) -> bool {
    self.sent.contains(draft_id)
  }

  pub fn is_withdrawn(&self, draft_id: &str) -> bool {
    self.withdrawn.contains(draft_id)
  }

  pub fn is_seen(&self, key: &Key) -> bool {
    self.seen.contains(key)
  }

  pub fn is_held(&self, key: &Key) -> bool {
    self.held.contains(key)
  }
}

/// The event types [`read`] folds, and the fork marker that `copied_draft_outcomes` reads.
const LOG_TYPES: [&str; 7] = [
  event_types::DRAFT_REGISTERED,
  event_types::DRAFT_SENT,
  event_types::DRAFT_WITHDRAWN,
  event_types::AUTO_REPLY_SKIPPED,
  event_types::AUTO_REPLY_SEEN,
  event_types::AUTO_REPLY_HELD,
  event_types::CLONE_START,
];

/// Reads the handler's records from `session`'s log.
pub fn read(features: &FeatureContext, session: &str) -> Result<Log> {
  let history = features
    .store
    .load_typed_facts_view_sync(session, &LOG_TYPES)
    .context("read the session log for the auto-reply")?;
  // A successor session carries its source's drafts, whose outcomes the source holds.
  let copied = features
    .store
    .copied_draft_outcomes(session, &history)
    .context("read the copied drafts for the auto-reply")?;
  let mut log = Log {
    records: Vec::new(),
    sent: BTreeSet::new(),
    withdrawn: BTreeSet::new(),
    seen: BTreeSet::new(),
    held: BTreeSet::new(),
  };
  for event in history.iter().chain(&copied) {
    match event.get("type").and_then(CompactValue::as_str) {
      Some(event_types::DRAFT_REGISTERED) => {
        let Some(reply) = event.get(REPLY_TO).map(CompactValue::to_value) else {
          continue;
        };
        if reply.is_null() {
          continue;
        }
        let reply: ReplyTo = from_stored(&reply).context("a draft's reply_to is unreadable")?;
        let record = Record {
          channel: reply.channel.clone(),
          ts: reply.ts.parse()?,
          place: reply.place,
          covered: covered_of(&Value::from(reply.covered))?,
          outcome: Outcome::Draft {
            draft_id: required(event, DRAFT_ID)?.to_string(),
            needs_operator: reply.kind == Kind::NeedsOperator,
          },
        };
        log.records.push(record);
      }
      Some(event_types::DRAFT_SENT) => {
        log.sent.insert(required(event, DRAFT_ID)?.to_string());
      }
      Some(event_types::DRAFT_WITHDRAWN) => {
        log.withdrawn.insert(required(event, DRAFT_ID)?.to_string());
      }
      Some(event_types::AUTO_REPLY_SKIPPED) => {
        let record = Record {
          channel: required(event, "channel")?.to_string(),
          ts: required(event, "ts")?.parse()?,
          place: serde_json::from_value(value_of(event, "place")?)
            .context("a skipped row's place is unreadable")?,
          covered: covered_of(&value_of(event, "covered")?)?,
          outcome: Outcome::Skipped { reason: required(event, "reason")?.to_string() },
        };
        log.records.push(record);
      }
      Some(event_types::AUTO_REPLY_SEEN) => {
        let key = (required(event, "channel")?.to_string(), required(event, "ts")?.parse()?);
        log.seen.insert(key);
      }
      Some(event_types::AUTO_REPLY_HELD) => {
        let key = (required(event, "channel")?.to_string(), required(event, "ts")?.parse()?);
        log.held.insert(key);
      }
      _ => {}
    }
  }
  Ok(log)
}

/// A skipped burst's row.
pub struct SkippedRow<'a> {
  pub channel: &'a str,
  pub ts: SlackTs,
  pub asker: &'a str,
  pub text: &'a str,
  pub place: Place,
  pub reason: RowReason,
  pub covered: &'a [SlackTs],
}

/// Appends a skipped burst's `auto_reply_skipped` row.
pub async fn write_skipped(
  features: &FeatureContext,
  session: &str,
  row: SkippedRow<'_>,
) -> Result<()> {
  let event = json!({
    "type": event_types::AUTO_REPLY_SKIPPED,
    "id": Uuid::new_v4().to_string(),
    ACTOR_FIELD: ACTOR_SYSTEM,
    "channel": row.channel,
    "ts": row.ts.to_string(),
    "asker": row.asker,
    "text": row.text,
    "place": row.place,
    "reason": row.reason.as_str(),
    "covered": row.covered.iter().map(ToString::to_string).collect::<Vec<String>>(),
  });
  features
    .store
    .persist_and_broadcast(session, event)
    .await
    .context("append the auto-reply skipped row")?;
  Ok(())
}

/// Appends the `auto_reply_seen` mark of a row.
pub async fn write_seen(features: &FeatureContext, session: &str, key: &Key) -> Result<()> {
  let event = json!({
    "type": event_types::AUTO_REPLY_SEEN,
    "id": Uuid::new_v4().to_string(),
    ACTOR_FIELD: ACTOR_SYSTEM,
    "channel": key.0,
    "ts": key.1.to_string(),
  });
  features
    .store
    .persist_and_broadcast(session, event)
    .await
    .context("append the auto-reply seen mark")?;
  Ok(())
}

/// Appends the `auto_reply_held` mark of a draft that Slack can no longer send.
pub async fn write_held(features: &FeatureContext, session: &str, key: &Key) -> Result<()> {
  let event = json!({
    "type": event_types::AUTO_REPLY_HELD,
    "id": Uuid::new_v4().to_string(),
    ACTOR_FIELD: ACTOR_SYSTEM,
    "channel": key.0,
    "ts": key.1.to_string(),
  });
  features
    .store
    .persist_and_broadcast(session, event)
    .await
    .context("append the auto-reply held mark")?;
  Ok(())
}

/// One string field of an event. A missing field is an error: the handler's events always carry their fields.
fn required<'a>(event: &'a ChatEvent, field: &str) -> Result<&'a str> {
  match event.get(field).and_then(CompactValue::as_str) {
    Some(text) => Ok(text),
    None => bail!("a session event has no {field} field"),
  }
}

/// One field of an event as a JSON value. A missing field is an error.
fn value_of(event: &ChatEvent, field: &str) -> Result<Value> {
  match event.get(field) {
    Some(value) => Ok(value.to_value()),
    None => bail!("a session event has no {field} field"),
  }
}

/// The Slack times a record covers, in the order the record wrote them. A record covers at least one message.
fn covered_of(value: &Value) -> Result<Vec<SlackTs>> {
  let Some(list) = value.as_array() else {
    bail!("a record's covered list is not a list");
  };
  if list.is_empty() {
    bail!("a record covers no message");
  }
  let mut covered = Vec::with_capacity(list.len());
  for ts in list {
    let text = ts.as_str().context("a covered message's time is not a string")?;
    covered.push(text.parse()?);
  }
  Ok(covered)
}
