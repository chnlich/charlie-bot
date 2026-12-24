//! The shared thread-contract engine: the persisted origin formats of the chat platforms. A thread's origin is stored in
//! its session's metadata slot, its listener file names are built from the origin's fields, and its read point is keyed
//! by the thread id. A platform states its origin fields once as an `OriginShape`; its listener place functions are
//! built here from that shape, so every platform's keys follow one format. The tests pin the bytes that the stored
//! records carry, so a change to a key name, its order or its separator fails before a stored session or a listener
//! file stops reading.

use std::path::Path;

use charliebot_services::listener::ListenerPlace;
use serde_json::{Map, Value, json};

use crate::listener::place::{split_key, str_field};
use crate::listener::session_place::{HeldPlace, held_by_another, open_summons, places_of};
use crate::thread_base::ThreadPlatform;

/// What a session answers on one platform, which decides its contract part.
pub enum Listening {
  Nothing,
  /// One thread: the one it was summoned from, or the one it listens to.
  Thread(Value),
  /// One whole channel, by its id.
  Channel(String),
  /// More than one place, as the lines that list them.
  Several(String),
}

/// What `session_id` answers on the platform, from its stored summons origin and its listener files.
pub fn listening(
  platform: &ThreadPlatform,
  stored: Option<Value>,
  home: &Path,
  session_id: &str,
) -> anyhow::Result<Listening> {
  let places = places_of(home, platform, session_id)?;
  // Beside held places, a summons thread that another session took over is no choice of this session.
  let stored = match stored {
    Some(origin) if !places.is_empty() && held_by_another(home, platform, session_id, &origin)? => {
      None
    }
    stored => stored,
  };
  if let Some(origin) = &stored {
    let key = (platform.listener.key_of)(origin);
    if places.iter().all(|place| key.as_deref() == Some(place.key.as_str())) {
      return Ok(Listening::Thread(origin.clone()));
    }
  }
  Ok(match (stored, places.as_slice()) {
    (None, []) => Listening::Nothing,
    (None, [only]) => match &only.origin {
      Some(origin) => Listening::Thread(origin.clone()),
      None => Listening::Channel(only.channel_id(platform)?),
    },
    (stored, places) => {
      let summons = open_summons(home, platform, session_id, stored.as_ref(), places)?;
      Listening::Several(place_lines(platform, summons.as_deref(), places)?)
    }
  })
}

/// One line for each place a session holds on the platform, and one for the thread it was summoned from when no place is
/// that thread, each with the `--thread` value that answers it.
fn place_lines(
  platform: &ThreadPlatform,
  summons: Option<&str>,
  places: &[HeldPlace],
) -> anyhow::Result<String> {
  let message = format!("<要回复消息的 {}>", platform.id_label);
  let mut lines = vec![format!("本会话在 {} 监听多个地点：", platform.display_name)];
  for place in places {
    let label = place.label_line();
    let channel = split_key(&place.key, 3).or_else(|| split_key(&place.key, 2));
    let channel = channel.map(|parts| parts[1].to_string()).unwrap_or_default();
    lines.push(match place.thread_id(platform) {
      Some(thread) => {
        format!("- {label}：channel `{channel}`，线程 `{thread}`，`--thread {thread}`")
      }
      None => format!("- {label}：channel `{channel}`，整个频道，`--thread {message}`"),
    });
  }
  if let Some(thread) = summons {
    lines.push(format!("- 召唤线程：`{thread}`，`--thread {thread}`"));
  }
  lines.push("回复、确认和读命令都用 `--thread` 指明地点，省略时命令被拒。".to_string());
  Ok(lines.join("\n"))
}

/// A platform's origin shape: the fields of its thread origin, in the order its stored record and its listener file key
/// spell them.
pub trait OriginShape: 'static {
  /// The thread origin's fields. The first two name the channel, and the last names the thread, whose id keys its read
  /// point. A thread's listener file key is the three values joined by `-`.
  const FIELDS: [&'static str; 3];
  /// The field that a thread origin built from a channel's key also carries, set to the channel's id. Discord's channel
  /// listener writes its thread origins with it; the other platforms write none.
  const CHANNEL_ID_FIELD: Option<&'static str> = None;
}

/// The listener place functions of a platform whose origins have the shape `S`.
pub const fn listener_place<S: OriginShape>() -> ListenerPlace {
  ListenerPlace {
    key_of: key_of::<S>,
    channel_key_of: channel_key_of::<S>,
    thread_of: thread_of::<S>,
    origin_of_key: origin_of_key::<S>,
    thread_origin_in_channel: thread_origin_in_channel::<S>,
  }
}

/// The listener file key of the thread `origin` names: its three fields joined by `-`.
fn key_of<S: OriginShape>(origin: &Value) -> Option<String> {
  join_fields(origin, &S::FIELDS)
}

/// The listener file key of the channel that holds the thread `origin` names: its channel fields joined by `-`.
fn channel_key_of<S: OriginShape>(origin: &Value) -> Option<String> {
  join_fields(origin, &S::FIELDS[..2])
}

/// The thread id that keys the thread `origin` names: its thread field.
fn thread_of<S: OriginShape>(origin: &Value) -> Option<String> {
  str_field(origin, S::FIELDS[2])
}

/// The origin a thread's listener file key names.
fn origin_of_key<S: OriginShape>(key: &str) -> Option<Value> {
  let parts = split_key(key, 3)?;
  Some(Value::Object(
    S::FIELDS.iter().zip(parts).map(|(field, part)| (field.to_string(), json!(part))).collect(),
  ))
}

/// The origin of one thread of the channel a channel's listener file key names.
fn thread_origin_in_channel<S: OriginShape>(channel_key: &str, thread_id: &str) -> Option<Value> {
  let parts = split_key(channel_key, 2)?;
  let mut origin = Map::new();
  origin.insert(S::FIELDS[0].to_string(), json!(parts[0]));
  origin.insert(S::FIELDS[1].to_string(), json!(parts[1]));
  origin.insert(S::FIELDS[2].to_string(), json!(thread_id));
  if let Some(field) = S::CHANNEL_ID_FIELD {
    origin.insert(field.to_string(), json!(parts[1]));
  }
  Some(Value::Object(origin))
}

/// The `-`-joined values of `fields` in `origin`, or None when one of them is absent.
fn join_fields(origin: &Value, fields: &[&str]) -> Option<String> {
  let values: Option<Vec<String>> = fields.iter().map(|field| str_field(origin, field)).collect();
  values.map(|values| values.join("-"))
}

#[cfg(test)]
mod compat_tests {
  use charliebot_services::listener::ListenerPlace;
  use serde_json::Value;

  use crate::platforms::discord::metadata::{DISCORD_ORIGIN, DiscordOrigin};
  use crate::platforms::discord::thread_contract::DISCORD;
  use crate::platforms::feishu::metadata::{FEISHU_ORIGIN, FeishuOrigin};
  use crate::platforms::feishu::thread_contract::FEISHU;
  use crate::platforms::slack::metadata::{SLACK_ORIGIN, SlackOrigin};
  use crate::platforms::slack::thread_contract::SLACK;
  use crate::thread_base::ThreadPlatform;

  const SLACK_THREAD_TS: &str = "1700000000.000100";
  const SLACK_ORIGIN_BYTES: &str =
    r#"{"team_id":"T1","channel_id":"C1","thread_ts":"1700000000.000100"}"#;
  const SLACK_THREAD_KEY: &str = "T1-C1-1700000000.000100";
  const SLACK_CHANNEL_KEY: &str = "T1-C1";

  const FEISHU_ORIGIN_BYTES: &str =
    r#"{"tenant_key":"tk_synthetic","chat_id":"oc_synthetic","root_id":"om_synthetic_root"}"#;
  const FEISHU_THREAD_KEY: &str = "tk_synthetic-oc_synthetic-om_synthetic_root";
  const FEISHU_CHANNEL_KEY: &str = "tk_synthetic-oc_synthetic";

  const DISCORD_ORIGIN_BYTES: &str =
    r#"{"guild_id":"G1","parent_channel_id":"P1","thread_id":"T1"}"#;
  const DISCORD_THREAD_KEY: &str = "G1-P1-T1";
  const DISCORD_CHANNEL_KEY: &str = "G1-P1";
  /// A channel listener's thread origin carries the parent channel again as `channel_id`.
  const DISCORD_CHANNEL_THREAD_ORIGIN_BYTES: &str =
    r#"{"guild_id":"G1","parent_channel_id":"P1","thread_id":"T1","channel_id":"P1"}"#;

  /// The compact JSON bytes of a value, the form a stored record holds.
  fn bytes(value: &Value) -> String {
    serde_json::to_string(value).expect("a JSON value serializes")
  }

  /// The listener place's functions read one platform's file names and origins as its stored records do: the thread
  /// key of the origin, the channel key of the origin, the thread id, and the origins the keys name.
  fn assert_place_bytes(
    platform: &ThreadPlatform,
    origin: &str,
    thread_key: &str,
    channel_key: &str,
    key_origin: &str,
    channel_origin: Option<&str>,
  ) {
    let place: &ListenerPlace = &platform.listener;
    let origin: Value = serde_json::from_str(origin).expect("the fixture origin parses");
    assert_eq!(
      (place.key_of)(&origin).as_deref(),
      Some(thread_key),
      "{} thread key",
      platform.name
    );
    assert_eq!(
      (place.channel_key_of)(&origin).as_deref(),
      Some(channel_key),
      "{} channel key",
      platform.name
    );
    let from_key = (place.origin_of_key)(thread_key).expect("the thread key names its origin");
    assert_eq!(bytes(&from_key), key_origin, "{} origin of the thread key", platform.name);
    assert_eq!(
      (place.key_of)(&from_key).as_deref(),
      Some(thread_key),
      "{} key round trip",
      platform.name
    );
    if let Some(channel_origin) = channel_origin {
      let from_channel =
        (place.thread_origin_in_channel)(channel_key, &thread_id_of(platform, &origin))
          .expect("the channel key names a thread origin");
      assert_eq!(
        bytes(&from_channel),
        channel_origin,
        "{} thread origin in the channel",
        platform.name
      );
    }
  }

  /// The thread id that keys a fixture origin's read point, read through the platform's own function.
  fn thread_id_of(platform: &ThreadPlatform, origin: &Value) -> String {
    (platform.listener.thread_of)(origin).expect("the origin names its thread id")
  }

  #[test]
  fn slack_persisted_origin_keys_match_main() {
    assert_eq!(SLACK_ORIGIN, "slack_origin");
    assert_eq!(SLACK.origin_field, SLACK_ORIGIN);
    assert_eq!(SLACK.notice_key(), "slack_notice");
    assert_eq!(SLACK.backfill_key(), "slack_backfill");

    let stored: SlackOrigin =
      serde_json::from_str(SLACK_ORIGIN_BYTES).expect("a stored Slack origin deserializes");
    assert_eq!(stored.team_id, "T1");
    assert_eq!(stored.channel_id, "C1");
    assert_eq!(stored.thread_ts, SLACK_THREAD_TS);
    assert_place_bytes(
      &SLACK,
      SLACK_ORIGIN_BYTES,
      SLACK_THREAD_KEY,
      SLACK_CHANNEL_KEY,
      SLACK_ORIGIN_BYTES,
      Some(SLACK_ORIGIN_BYTES),
    );
    assert_eq!(
      thread_id_of(&SLACK, &serde_json::from_str(SLACK_ORIGIN_BYTES).unwrap()),
      SLACK_THREAD_TS
    );
  }

  #[test]
  fn feishu_persisted_origin_keys_match_main() {
    assert_eq!(FEISHU_ORIGIN, "feishu_origin");
    assert_eq!(FEISHU.origin_field, FEISHU_ORIGIN);
    assert_eq!(FEISHU.notice_key(), "feishu_notice");
    assert_eq!(FEISHU.backfill_key(), "feishu_backfill");

    let stored: FeishuOrigin =
      serde_json::from_str(FEISHU_ORIGIN_BYTES).expect("a stored Feishu origin deserializes");
    assert_eq!(stored.tenant_key, "tk_synthetic");
    assert_eq!(stored.chat_id, "oc_synthetic");
    assert_eq!(stored.root_id, "om_synthetic_root");
    assert_eq!(stored.thread_id, None, "a stored origin without a thread id reads as absent");
    let written = FeishuOrigin { thread_id: None, ..stored };
    assert_eq!(
      serde_json::to_string(&written).expect("a Feishu origin serializes"),
      r#"{"tenant_key":"tk_synthetic","chat_id":"oc_synthetic","root_id":"om_synthetic_root","thread_id":null}"#,
    );
    assert_place_bytes(
      &FEISHU,
      FEISHU_ORIGIN_BYTES,
      FEISHU_THREAD_KEY,
      FEISHU_CHANNEL_KEY,
      FEISHU_ORIGIN_BYTES,
      Some(FEISHU_ORIGIN_BYTES),
    );
  }

  #[test]
  fn discord_persisted_origin_keys_match_main() {
    assert_eq!(DISCORD_ORIGIN, "discord_origin");
    assert_eq!(DISCORD.origin_field, DISCORD_ORIGIN);
    assert_eq!(DISCORD.notice_key(), "discord_notice");
    assert_eq!(DISCORD.backfill_key(), "discord_backfill");

    let stored: DiscordOrigin =
      serde_json::from_str(DISCORD_ORIGIN_BYTES).expect("a stored Discord origin deserializes");
    assert_eq!(stored.guild_id, "G1");
    assert_eq!(stored.parent_channel_id, "P1");
    assert_eq!(stored.thread_id, "T1");
    assert_place_bytes(
      &DISCORD,
      DISCORD_ORIGIN_BYTES,
      DISCORD_THREAD_KEY,
      DISCORD_CHANNEL_KEY,
      DISCORD_ORIGIN_BYTES,
      Some(DISCORD_CHANNEL_THREAD_ORIGIN_BYTES),
    );
  }
}
