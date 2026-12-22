//! The `im.message.receive_v1` event: its parsing, and the verdict on each event. A person's `@` of the bot in a group is a
//! summon, unless a listened place takes it. Every other group message, from a person or from an app, is a listened
//! message: a listened place takes it, and nothing else does. A person's message in a one-to-one chat is a direct
//! message, which `listener_intake` takes from the operator alone.
//! Whether a summon's sender may summon is decided after this module, against `feishu.allowed_users`
//! (`listener_intake`).

use anyhow::{Context, bail};
use serde_json::Value;

use crate::platforms::feishu::fields::{
  CHAT_ID, CREATE_TIME, MESSAGE_ID, MESSAGE_TYPE, ROOT_ID, SENDER, SENDER_TYPE, TENANT_KEY,
  THREAD_ID,
};

/// The event type this module parses.
pub const RECEIVE_EVENT: &str = "im.message.receive_v1";

/// The message fields the rules and the adapter read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
  pub tenant_key: String,
  pub chat_id: String,
  /// The message's own id (`om_…`).
  pub message_id: String,
  /// The root message of the thread the message belongs to. It is None when the event names none.
  pub root_id: Option<String>,
  /// The thread's id (`omt_…`). It is None while the message is not in a thread.
  pub thread_id: Option<String>,
  /// The creation time in milliseconds, as Feishu writes it.
  pub create_time: String,
  /// The sender's id: the open_id of a person, the app id of a bot's post.
  pub sender_id: String,
  /// Whether the sender is an app (a bot's post), not a person.
  pub bot: bool,
  pub mentions: Vec<Mention>,
  /// The text the message shows, with its mentions named. None for a message that carries no text, such as an attachment.
  pub text: Option<String>,
}

/// One `@` mention in a message: the placeholder key the content uses, the mentioned open_id and its name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mention {
  pub key: String,
  pub open_id: String,
  pub name: String,
}

/// The verdict on one event.
#[derive(Debug, PartialEq, Eq)]
pub enum Inbound {
  /// A person mentioned the bot in a group: a summon, unless a listened place takes the mention.
  Summon(Message),
  /// A group message that is not a summon: the listened place it reaches takes it, or nothing does.
  Listened(Message),
  /// A person's message in a one-to-one chat with the bot.
  Direct(Message),
  /// The event is not for the thread entrypoint.
  Drop(Drop),
}

/// Why an event is dropped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Drop {
  /// The event is another type.
  OtherEvent,
  /// The sender is neither a person nor an app.
  UnknownSender,
  /// The message comes from a chat of another kind, or from an app in a one-to-one chat.
  NotGroup,
}

/// The classification of one event against the bot's open_id (`classify`). A malformed event fails.
pub fn classify(event: &Value, bot_open_id: &str) -> anyhow::Result<Inbound> {
  if text_at(event, &["header", "event_type"])? != RECEIVE_EVENT {
    return Ok(Inbound::Drop(Drop::OtherEvent));
  }
  let body = event.get("event").context("the event has no event object")?;
  let sender = body.get(SENDER).context("the event has no sender")?;
  let bot = match text_at(sender, &[SENDER_TYPE])? {
    "user" => false,
    "app" => true,
    _ => return Ok(Inbound::Drop(Drop::UnknownSender)),
  };
  let sender_id = sender_id_of(sender, bot)?;
  let raw = body.get("message").context("the event has no message")?;
  let direct = match text_at(raw, &["chat_type"])? {
    "group" => false,
    "p2p" if !bot => true,
    _ => return Ok(Inbound::Drop(Drop::NotGroup)),
  };
  let mentions = mentions_of(raw)?;
  let mentioned = mentions.iter().any(|mention| mention.open_id == bot_open_id);
  let message_type = text_at(raw, &[MESSAGE_TYPE])?;
  let text = (message_type == "text")
    .then(|| render_text(message_type, text_at(raw, &["content"])?, &mentions))
    .transpose()?;
  let message = Message {
    tenant_key: text_at(event, &["header", TENANT_KEY])?.to_string(),
    chat_id: text_at(raw, &[CHAT_ID])?.to_string(),
    message_id: text_at(raw, &[MESSAGE_ID])?.to_string(),
    root_id: optional_text(raw, ROOT_ID)?,
    thread_id: optional_text(raw, THREAD_ID)?,
    create_time: text_at(raw, &[CREATE_TIME])?.to_string(),
    sender_id,
    bot,
    mentions,
    text,
  };
  if direct {
    return Ok(Inbound::Direct(message));
  }
  if mentioned && !bot {
    return Ok(Inbound::Summon(message));
  }
  Ok(Inbound::Listened(message))
}

/// The id of an event's sender: a person's open_id, or an app's app id (or open_id, where Feishu names the app by it).
fn sender_id_of(sender: &Value, bot: bool) -> anyhow::Result<String> {
  if !bot {
    return Ok(text_at(sender, &["sender_id", "open_id"])?.to_string());
  }
  for field in ["app_id", "open_id"] {
    if let Some(id) = sender.get("sender_id").and_then(|id| id.get(field)).and_then(Value::as_str) {
      return Ok(id.to_string());
    }
  }
  bail!("a bot's event names neither an app_id nor an open_id as its sender")
}

impl Message {
  /// The root message id that names the session's thread: the thread's root when the message is in a thread, else the
  /// message itself. A summon finds its session through this id before the thread exists.
  pub fn thread_root(&self) -> anyhow::Result<&str> {
    if self.thread_id.is_none() {
      return Ok(&self.message_id);
    }
    match self.root_id.as_deref() {
      Some(root) => Ok(root),
      None => {
        bail!("message {} is in thread {:?} but names no root", self.message_id, self.thread_id)
      }
    }
  }
}

/// The mentions of one message object, in order (`mentions[]`). The event carries each mention's `id` as an object
/// with an `open_id`. The message list carries the open_id as the `id` string. A mention in neither shape fails.
pub fn mentions_of(message: &Value) -> anyhow::Result<Vec<Mention>> {
  let Some(list) = message.get("mentions").filter(|value| !value.is_null()) else {
    return Ok(Vec::new());
  };
  let list = list.as_array().context("the message's mentions are not a list")?;
  list
    .iter()
    .map(|mention| {
      let id = mention.get("id").context("a mention has no id")?;
      let open_id = match id {
        Value::String(open_id) => open_id.as_str(),
        Value::Object(_) => text_at(id, &["open_id"])?,
        _ => bail!("a mention's id is neither a string nor an object"),
      };
      Ok(Mention {
        key: text_at(mention, &["key"])?.to_string(),
        open_id: open_id.to_string(),
        name: mention.get("name").and_then(Value::as_str).unwrap_or_default().to_string(),
      })
    })
    .collect()
}

/// The text a message shows: a text message's `text` with each mention placeholder replaced by `@<name>`. Any other
/// message type shows its content as written, so the keys of its images and files stay readable.
pub fn render_text(
  message_type: &str,
  content: &str,
  mentions: &[Mention],
) -> anyhow::Result<String> {
  if message_type != "text" {
    return Ok(content.to_string());
  }
  let parsed: Value =
    serde_json::from_str(content).context("a text message's content is not JSON")?;
  let mut text = parsed
    .get("text")
    .and_then(Value::as_str)
    .context("a text message's content has no text")?
    .to_string();
  for mention in mentions {
    text = text.replace(&mention.key, &format!("@{}", mention.name));
  }
  Ok(text)
}

/// The string at a path of object keys, or an error naming the missing key.
fn text_at<'a>(object: &'a Value, path: &[&str]) -> anyhow::Result<&'a str> {
  let mut value = object;
  for key in path {
    value = value.get(*key).with_context(|| format!("the event has no {}", path.join(".")))?;
  }
  value.as_str().with_context(|| format!("{} is not a string", path.join(".")))
}

/// A string field that may be absent or empty: absent and empty both read as None.
fn optional_text(object: &Value, key: &str) -> anyhow::Result<Option<String>> {
  match object.get(key) {
    None | Some(Value::Null) => Ok(None),
    Some(value) => {
      let text = value.as_str().with_context(|| format!("{key} is not a string"))?;
      Ok((!text.is_empty()).then(|| text.to_string()))
    }
  }
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::*;

  const BOT: &str = "ou_synthetic_bot";
  const HUMAN: &str = "ou_synthetic_user";

  /// A group message from `sender` with the given message fields merged over the defaults.
  fn event(sender_type: &str, sender: &str, chat_type: &str, extra: Value) -> Value {
    let mut message = json!({
      "message_id": "om_100",
      "chat_id": "oc_synthetic",
      "chat_type": chat_type,
      "create_time": "1700000000000",
      "message_type": "text",
      "content": "{\"text\":\"@_user_1 hello\"}",
      "mentions": [{"key": "@_user_1", "id": {"open_id": BOT}, "name": "CharlieBot"}],
    });
    if let (Value::Object(base), Value::Object(extra)) = (&mut message, extra) {
      base.extend(extra);
    }
    json!({
      "schema": "2.0",
      "header": {"event_id": "ev_1", "event_type": RECEIVE_EVENT, "tenant_key": "tk_synthetic"},
      "event": {
        "sender": {"sender_id": {"open_id": sender}, "sender_type": sender_type},
        "message": message,
      },
    })
  }

  #[test]
  fn a_mention_from_a_human_in_a_group_is_a_summon() {
    let inbound = classify(&event("user", HUMAN, "group", json!({})), BOT).unwrap();
    let Inbound::Summon(message) = inbound else { panic!("expected a summon, got {inbound:?}") };
    assert_eq!(message.message_id, "om_100");
    assert_eq!(message.thread_root().unwrap(), "om_100");
    assert_eq!(message.mentions[0].open_id, BOT);
  }

  #[test]
  fn a_thread_message_without_a_mention_is_a_listened_message_of_its_thread() {
    let extra = json!({"thread_id": "omt_1", "root_id": "om_50", "mentions": []});
    let inbound = classify(&event("user", HUMAN, "group", extra), BOT).unwrap();
    let Inbound::Listened(message) = inbound else {
      panic!("expected a listened message, got {inbound:?}")
    };
    assert_eq!(message.thread_root().unwrap(), "om_50");
    assert!(!message.bot);
    assert_eq!(message.sender_id, HUMAN);
  }

  #[test]
  fn a_top_level_group_message_without_a_mention_is_listened_too() {
    let extra = json!({"mentions": []});
    let inbound = classify(&event("user", HUMAN, "group", extra), BOT).unwrap();
    let Inbound::Listened(message) = inbound else {
      panic!("expected a listened message, got {inbound:?}")
    };
    assert_eq!(message.thread_root().unwrap(), "om_100");
  }

  #[test]
  fn an_app_message_is_a_listened_bot_post_named_by_its_app_id() {
    let mut app = event("app", BOT, "group", json!({"mentions": []}));
    app["event"]["sender"]["sender_id"] = json!({"app_id": "cli_synthetic_alert"});
    let Inbound::Listened(message) = classify(&app, BOT).unwrap() else {
      panic!("expected a listened bot post")
    };
    assert!(message.bot);
    assert_eq!(message.sender_id, "cli_synthetic_alert");
  }

  #[test]
  fn a_bot_mention_in_a_group_is_listened_and_never_a_summon() {
    let inbound = classify(&event("app", BOT, "group", json!({})), BOT).unwrap();
    assert!(matches!(inbound, Inbound::Listened(ref message) if message.bot), "got {inbound:?}");
  }

  #[test]
  fn an_unknown_sender_type_is_dropped() {
    let inbound = classify(&event("anonymous", HUMAN, "group", json!({})), BOT).unwrap();
    assert_eq!(inbound, Inbound::Drop(Drop::UnknownSender));
  }

  #[test]
  fn a_mention_inside_a_thread_summons_that_thread() {
    let extra = json!({"thread_id": "omt_1", "root_id": "om_50"});
    let inbound = classify(&event("user", HUMAN, "group", extra), BOT).unwrap();
    let Inbound::Summon(message) = inbound else { panic!("expected a summon, got {inbound:?}") };
    assert_eq!(message.thread_root().unwrap(), "om_50");
  }

  #[test]
  fn a_mention_from_any_human_is_classified_without_a_list_of_senders() {
    let inbound =
      classify(&event("user", "ou_synthetic_stranger", "group", json!({})), BOT).unwrap();
    assert!(matches!(inbound, Inbound::Summon(_)), "got {inbound:?}");
  }

  #[test]
  fn a_one_to_one_message_from_a_person_is_direct_and_from_an_app_is_dropped() {
    let inbound = classify(&event("user", HUMAN, "p2p", json!({})), BOT).unwrap();
    assert!(matches!(inbound, Inbound::Direct(_)), "got {inbound:?}");
    let inbound = classify(&event("app", BOT, "p2p", json!({})), BOT).unwrap();
    assert_eq!(inbound, Inbound::Drop(Drop::NotGroup));
  }

  #[test]
  fn another_event_type_is_dropped() {
    let mut other = event("user", HUMAN, "group", json!({}));
    other["header"]["event_type"] = json!("im.chat.member.bot.added_v1");
    assert_eq!(classify(&other, BOT).unwrap(), Inbound::Drop(Drop::OtherEvent));
  }

  #[test]
  fn an_event_without_its_sender_is_an_error() {
    let mut malformed = event("user", HUMAN, "group", json!({}));
    malformed["event"].as_object_mut().unwrap().remove("sender");
    assert!(classify(&malformed, BOT).is_err());
  }

  #[test]
  fn a_text_message_renders_its_mention_as_the_name() {
    let mentions =
      vec![Mention { key: "@_user_1".into(), open_id: BOT.into(), name: "CharlieBot".into() }];
    let text = render_text("text", "{\"text\":\"@_user_1 hello\"}", &mentions).unwrap();
    assert_eq!(text, "@CharlieBot hello");
  }

  #[test]
  fn an_image_message_renders_its_content_as_written() {
    let text = render_text("image", "{\"image_key\":\"img_v2_1\"}", &[]).unwrap();
    assert_eq!(text, "{\"image_key\":\"img_v2_1\"}");
  }
}
