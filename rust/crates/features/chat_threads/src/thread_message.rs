//! Shared message data and id ordering for thread readers and entries.

use anyhow::Context;
use charliebot_store::metadata::UtcDateTime;
use serde_json::Value;

/// How a platform orders its message ids (`ThreadPlatform::id_key`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdOrdering {
  /// Slack's dotted ts strings, ordered as text (`str`).
  Text,
  /// Discord's snowflakes, ordered as unsigned integers.
  Snowflake,
  /// Feishu's `<create_time ms>-<message id>` composites, ordered by the milliseconds and then the message id.
  TimeThenId,
}

/// One message id's ordering key. Keys of one `IdOrdering` share a variant, so they compare by their value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum IdKey<'a> {
  Text(&'a str),
  Snowflake(u64),
  TimeThenId(u64, &'a str),
}

/// Discord's snowflake epoch: 2015-01-01T00:00:00Z in milliseconds.
const DISCORD_EPOCH_MILLIS: i64 = 1_420_070_400_000;

impl IdOrdering {
  /// The time a message id was posted at, in epoch milliseconds, read from the id itself: a Slack ts is
  /// `<seconds>.<micro>`, a Discord snowflake carries its millisecond timestamp above bit 22, and a Feishu composite
  /// starts with it. None when the id does not carry the time in that form.
  pub fn epoch_millis(self, id: &str) -> Option<i64> {
    match self {
      IdOrdering::Text => {
        let (seconds, fraction) = id.split_once('.').unwrap_or((id, "0"));
        let seconds: i64 = seconds.parse().ok()?;
        let micros: i64 = fraction.get(..3.min(fraction.len()))?.parse().ok()?;
        Some(seconds * 1000 + micros)
      }
      IdOrdering::Snowflake => {
        let snowflake: u64 = id.parse().ok()?;
        Some((snowflake >> 22) as i64 + DISCORD_EPOCH_MILLIS)
      }
      IdOrdering::TimeThenId => id.split_once('-')?.0.parse().ok(),
    }
  }

  /// The smallest Discord snowflake posted at or after `millis` (epoch milliseconds): its timestamp bits name that time
  /// and its worker and sequence bits are zero. A channel's messages after this id are the ones posted since that time.
  pub fn snowflake_at(millis: i64) -> String {
    (((millis - DISCORD_EPOCH_MILLIS) as u64) << 22).to_string()
  }

  /// The message id `id` names without its time prefix. An id that has none, such as a thread's root id, is returned as it
  /// is, so a whole-channel reply's `--thread` and a stored message id compare in one form.
  pub fn bare(self, id: &str) -> &str {
    match self {
      IdOrdering::Text | IdOrdering::Snowflake => id,
      IdOrdering::TimeThenId => id.split_once('-').map_or(id, |(_, message_id)| message_id),
    }
  }

  /// The ordering key of `id`. A snowflake that is not an unsigned integer, or a composite without its
  /// `<milliseconds>-` prefix, panics.
  pub fn key(self, id: &str) -> IdKey<'_> {
    match self {
      IdOrdering::Text => IdKey::Text(id),
      IdOrdering::Snowflake => IdKey::Snowflake(id.parse().unwrap_or_else(|error| {
        panic!("a Discord message id is an unsigned integer, got {id:?}: {error}")
      })),
      IdOrdering::TimeThenId => {
        let (millis, message_id) = id
          .split_once('-')
          .and_then(|(millis, message_id)| Some((millis.parse::<u64>().ok()?, message_id)))
          .unwrap_or_else(|| {
            panic!("a Feishu message id is <milliseconds>-<message id>, got {id:?}")
          });
        IdKey::TimeThenId(millis, message_id)
      }
    }
  }
}

/// One message as a thread reader returns it. `user` is None when the platform names none, and `text` is empty when it
/// names none. The remaining fields support keyed-post lookup and the reply freshness gate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadMessage {
  pub id: String,
  pub user: Option<String>,
  pub text: String,
  pub created_at: Option<String>,
  pub metadata: Option<Value>,
  /// The bot's id, or, where an app posted in a person's account, the app's id. None for a message a person typed.
  pub bot_id: Option<String>,
  /// The display name the platform's own message carries for its author, or None where the message carries none. A
  /// platform without one names the author by its lookup (`ThreadAdapter::sender_label`).
  pub author_name: Option<String>,
}

/// Whether `messages` hold a post of the bot, one that `is_own` names, with the text `text` made at or after
/// `created_after`: how a retry finds a post on a platform whose posts carry no key. An empty `created_after` sets no
/// bound.
pub(crate) fn holds_post<'a>(
  messages: impl Iterator<Item = &'a ThreadMessage>,
  is_own: impl Fn(&ThreadMessage) -> bool,
  text: &str,
  created_after: &str,
) -> anyhow::Result<bool> {
  let created_after =
    (!created_after.is_empty()).then(|| UtcDateTime::parse(created_after)).transpose()?;
  for message in messages.filter(|message| is_own(message) && message.text == text) {
    let created = message.created_at.as_deref().context("a thread message has no timestamp")?;
    let created = UtcDateTime::parse(created)?;
    if created_after.as_ref().is_none_or(|bound| created >= *bound) {
      return Ok(true);
    }
  }
  Ok(false)
}

/// The messages whose id sorts strictly above `read_point` under `id_key`. A None `read_point` passes every message
/// (`unread_after`).
pub fn unread_after<'a, T>(
  messages: &'a [T],
  message_id: impl Fn(&T) -> &str,
  read_point: Option<&str>,
  id_key: IdOrdering,
) -> Vec<&'a T> {
  let floor = read_point.map(|read_point| id_key.key(read_point));
  messages
    .iter()
    .filter(|message| floor.is_none_or(|floor| id_key.key(message_id(message)) > floor))
    .collect()
}
