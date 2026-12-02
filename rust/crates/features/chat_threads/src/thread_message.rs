//! Shared message data and id ordering for thread readers and entries.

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

impl IdOrdering {
  /// The ordering key of `id`. A snowflake that is not an unsigned integer, or a composite without its
  /// `<milliseconds>-` prefix, panics.
  pub fn key(self, id: &str) -> IdKey<'_> {
    match self {
      IdOrdering::Text => IdKey::Text(id),
      IdOrdering::Snowflake => IdKey::Snowflake(
        id.parse().unwrap_or_else(|error| panic!("a Discord message id is an unsigned integer, got {id:?}: {error}")),
      ),
      IdOrdering::TimeThenId => {
        let (millis, message_id) = id
          .split_once('-')
          .and_then(|(millis, message_id)| Some((millis.parse::<u64>().ok()?, message_id)))
          .unwrap_or_else(|| panic!("a Feishu message id is <milliseconds>-<message id>, got {id:?}"));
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
  pub bot_id: Option<String>,
  pub eligible: bool,
}

/// The eligible messages whose id sorts strictly above `watermark` under `id_key`. A None watermark passes every
/// eligible message (`unread_after`).
pub fn unread_after<'a, T>(
  messages: &'a [T],
  eligible: impl Fn(&T) -> bool,
  message_id: impl Fn(&T) -> &str,
  watermark: Option<&str>,
  id_key: IdOrdering,
) -> Vec<&'a T> {
  let floor = watermark.map(|watermark| id_key.key(watermark));
  messages
    .iter()
    .filter(|message| eligible(message) && floor.is_none_or(|floor| id_key.key(message_id(message)) > floor))
    .collect()
}
