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
use serde::de::DeserializeOwned;
use serde_json::json;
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
#[derive(Default)]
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
  let mut log = Log::default();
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
        log.records.push(Record {
          channel: reply.channel,
          ts: reply.ts.parse()?,
          place: reply.place,
          covered: covered_of(&reply.covered)?,
          outcome: Outcome::Draft {
            draft_id: field(event, DRAFT_ID)?,
            needs_operator: reply.kind == Kind::NeedsOperator,
          },
        });
      }
      Some(event_types::DRAFT_SENT) => {
        log.sent.insert(field(event, DRAFT_ID)?);
      }
      Some(event_types::DRAFT_WITHDRAWN) => {
        log.withdrawn.insert(field(event, DRAFT_ID)?);
      }
      Some(event_types::AUTO_REPLY_SKIPPED) => {
        let (channel, ts) = burst_named(event)?;
        log.records.push(Record {
          channel,
          ts,
          place: field(event, "place")?,
          covered: covered_of(&field::<Vec<String>>(event, "covered")?)?,
          outcome: Outcome::Skipped { reason: field(event, "reason")? },
        });
      }
      Some(event_types::AUTO_REPLY_SEEN) => {
        log.seen.insert(burst_named(event)?);
      }
      Some(event_types::AUTO_REPLY_HELD) => {
        log.held.insert(burst_named(event)?);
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
  write_mark(features, session, event_types::AUTO_REPLY_SEEN, key).await
}

/// Appends the `auto_reply_held` mark of a draft that Slack can no longer send.
pub async fn write_held(features: &FeatureContext, session: &str, key: &Key) -> Result<()> {
  write_mark(features, session, event_types::AUTO_REPLY_HELD, key).await
}

async fn write_mark(
  features: &FeatureContext,
  session: &str,
  event_type: &str,
  (channel, ts): &Key,
) -> Result<()> {
  let event = json!({
    "type": event_type,
    "id": Uuid::new_v4().to_string(),
    ACTOR_FIELD: ACTOR_SYSTEM,
    "channel": channel,
    "ts": ts,
  });
  features
    .store
    .persist_and_broadcast(session, event)
    .await
    .with_context(|| format!("append the {event_type} mark"))?;
  Ok(())
}

/// One field of an event. A missing field is an error: the handler's events always carry their fields.
fn field<T: DeserializeOwned>(event: &ChatEvent, name: &str) -> Result<T> {
  let value = event.get(name).with_context(|| format!("a session event has no {name} field"))?;
  serde_json::from_value(value.to_value())
    .with_context(|| format!("a session event's {name} field is unreadable"))
}

/// The channel and the Slack time that a row or a mark names.
fn burst_named(event: &ChatEvent) -> Result<(String, SlackTs)> {
  Ok((field(event, "channel")?, field::<String>(event, "ts")?.parse()?))
}

/// The Slack times a record covers, in the order the record wrote them. A record covers at least one message.
fn covered_of(times: &[String]) -> Result<Vec<SlackTs>> {
  if times.is_empty() {
    bail!("a record covers no message");
  }
  times.iter().map(|ts| ts.parse()).collect()
}
