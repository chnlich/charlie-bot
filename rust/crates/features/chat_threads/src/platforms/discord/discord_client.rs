//! The Discord REST client: one method per v10 endpoint, the bot token in an
//! `Authorization: Bot` header, the 429 policy in one place, and `DiscordAPIError` for a failed call. The helpers that
//! reason about ids, links, the intent and the permission bits are pure functions.

use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Context, bail};
use charliebot_compat::mimetypes_table::APPLICATION_JSON;
use charliebot_core::text_repr;
use http::{Method, StatusCode, header};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use regex::Regex;
use reqwest::{Client, Url};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::thread_base::ThreadReplyError;

/// The pinned major version of Discord's REST API every path hits.
pub const BASE_URL: &str = "https://discord.com/api/v10";

/// The application flag that unlocks message text over the gateway, and its limited variant.
const MESSAGE_CONTENT_FLAG: u64 = 1 << 18;
const MESSAGE_CONTENT_LIMITED_FLAG: u64 = 1 << 19;

/// The permission that grants everything else. A bot holding it never reports missing permissions.
pub const ADMINISTRATOR: u64 = 1 << 3;

/// The permission bits the Discord entrypoint needs, in table order, per
/// https://discord.com/developers/docs/topics/permissions.
pub const REQUIRED_PERMISSIONS: &[(&str, u64)] = &[
  ("VIEW_CHANNEL", 1 << 10),
  ("SEND_MESSAGES", 1 << 11),
  ("SEND_MESSAGES_IN_THREADS", 1 << 38),
  ("CREATE_PUBLIC_THREADS", 1 << 35),
  ("READ_MESSAGE_HISTORY", 1 << 16),
  ("ADD_REACTIONS", 1 << 6),
];

/// Discord's cap on a thread name. A longer name is cut, not refused.
const THREAD_NAME_MAX_CHARS: usize = 100;

/// The archive duration `start_thread_from_message` sends (`auto_archive_duration`'s default): seven days, in minutes.
const AUTO_ARCHIVE_DURATION_MINUTES: u64 = 10080;

/// Retries of one call after a 429. A third rate-limit answer gives up.
const MAX_429_RETRIES: usize = 2;

/// The page size of a message read, Discord's cap on one call.
const MESSAGE_PAGE_LIMIT: usize = 100;

/// The `User-Agent` every call sends.
const USER_AGENT_VALUE: &str = "DiscordBot (https://discord.com, charlie-bot)";

/// The timeout of each REST call: 5 seconds. reqwest's timeout bounds the whole call.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// Characters that stay unencoded in the percent-encoding of an emoji: ASCII letters, digits and `_.-~`.
const QUOTE_SET: &AsciiSet = &NON_ALPHANUMERIC.remove(b'_').remove(b'.').remove(b'-').remove(b'~');

/// The guild, channel and optional message id of a discord.com link, with an optional trailing newline before the end.
static MESSAGE_LINK: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"^https://discord\.com/channels/([0-9]+)/([0-9]+)(?:/([0-9]+))?\n?$")
    .expect("the link pattern is valid")
});

/// A Discord id as an integer. Ids are compared and sorted as numbers, never as strings, whose order flips whenever the
/// digit counts differ. A non-numeric id panics.
pub fn snowflake_key(snowflake: &str) -> u64 {
  snowflake.parse().unwrap_or_else(|error| {
    panic!("a Discord id is an unsigned integer, got {snowflake:?}: {error}")
  })
}

/// The ids of one discord.com channel or message link. `message_id` is None for a channel link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageLink {
  pub guild_id: String,
  pub channel_id: String,
  pub message_id: Option<String>,
}

/// The `MessageLink` parsed from one discord.com channel or message link. Any other text fails with the message below.
pub fn parse_message_link(url: &str) -> anyhow::Result<MessageLink> {
  let Some(captures) = MESSAGE_LINK.captures(url) else {
    bail!("not a discord.com channel/message link: {}", text_repr::str_repr(url));
  };
  Ok(MessageLink {
    guild_id: captures[1].to_string(),
    channel_id: captures[2].to_string(),
    message_id: captures.get(3).map(|id| id.as_str().to_string()),
  })
}

/// True when the application flags grant the message-content intent, the full flag or the limited one.
pub fn message_content_intent_enabled(application_flags: u64) -> bool {
  application_flags & (MESSAGE_CONTENT_FLAG | MESSAGE_CONTENT_LIMITED_FLAG) != 0
}

/// The names in `REQUIRED_PERMISSIONS` that the permission bitfield lacks, in table order. The list is
/// empty under ADMINISTRATOR.
pub fn missing_permissions(permissions: u64) -> Vec<&'static str> {
  if permissions & ADMINISTRATOR != 0 {
    return Vec::new();
  }
  REQUIRED_PERMISSIONS
    .iter()
    .filter(|(_, bit)| permissions & bit == 0)
    .map(|(name, _)| *name)
    .collect()
}

/// One failed Discord REST call: its method, path, HTTP status, Discord's error code (None when the body has none) and
/// the human message. The bot token never appears in it. The shape is the shared platform API error.
pub use charliebot_compat::api_error::ApiError as DiscordAPIError;

/// The wait a 429 asks for: the body's `retry_after` seconds, else the `Retry-After` header, else zero.
/// A header that is not a number fails the call.
pub fn retry_after_seconds(body: &[u8], retry_after_header: Option<&str>) -> anyhow::Result<f64> {
  if let Ok(Value::Object(object)) = serde_json::from_slice::<Value>(body)
    && let Some(seconds) = object.get("retry_after").and_then(Value::as_f64)
  {
    return Ok(seconds);
  }
  match retry_after_header {
    None => Ok(0.0),
    Some(text) => {
      text.trim().parse::<f64>().with_context(|| format!("Retry-After is not a number: {text:?}"))
    }
  }
}

/// A Discord user, as the messages, the bot's own user and the guild readbacks name it.
#[derive(Debug, Clone, Deserialize)]
pub struct User {
  pub id: String,
  pub username: String,
  #[serde(default)]
  pub global_name: Option<String>,
  #[serde(default)]
  pub bot: bool,
}

/// One file attached to a message.
#[derive(Debug, Clone, Deserialize)]
pub struct Attachment {
  pub url: String,
}

/// One message object of the REST API.
#[derive(Debug, Clone, Deserialize)]
pub struct Message {
  pub id: String,
  pub author: User,
  pub timestamp: String,
  #[serde(default)]
  pub content: Option<String>,
  #[serde(default)]
  pub attachments: Vec<Attachment>,
  #[serde(rename = "type", default)]
  pub kind: Option<i64>,
  #[serde(default)]
  pub webhook_id: Option<String>,
  /// The thread started from this message, when one was (`thread`). Its id is the message's id.
  #[serde(default)]
  pub thread: Option<StartedThread>,
  /// The message this one points at. It names a reply's target when `kind` is a reply.
  #[serde(default)]
  pub message_reference: Option<MessageReference>,
}

/// The pointer of one message at another.
#[derive(Debug, Clone, Deserialize)]
pub struct MessageReference {
  #[serde(default)]
  pub message_id: Option<String>,
}

/// A direct-message channel.
#[derive(Debug, Clone, Deserialize)]
pub struct DmChannel {
  pub id: String,
}

/// The thread a message started, as the message object names it: its id and its newest message's id.
#[derive(Debug, Clone, Deserialize)]
pub struct StartedThread {
  pub id: String,
  #[serde(default)]
  pub last_message_id: Option<String>,
}

/// A channel or thread object of the REST API. `permission_overwrites` is empty for a thread, which takes its parent's.
#[derive(Debug, Clone, Deserialize)]
pub struct Channel {
  pub id: String,
  #[serde(rename = "type")]
  pub kind: i64,
  #[serde(default)]
  pub name: Option<String>,
  #[serde(default)]
  pub parent_id: Option<String>,
  #[serde(default)]
  pub permission_overwrites: Vec<Overwrite>,
}

/// A channel permission overwrite. `kind` is 0 for a role and 1 for a member; `allow` and `deny` are decimal bitfields.
#[derive(Debug, Clone, Deserialize)]
pub struct Overwrite {
  pub id: String,
  #[serde(rename = "type")]
  pub kind: i64,
  pub allow: String,
  pub deny: String,
}

/// A guild object as `GET /guilds/{id}` answers it: its id, which is the id of its `@everyone` role, and its owner.
#[derive(Debug, Clone, Deserialize)]
pub struct GuildDetail {
  pub id: String,
  pub owner_id: String,
}

/// A role of a guild, with its permission bitfield as Discord writes it, a decimal string.
#[derive(Debug, Clone, Deserialize)]
pub struct Role {
  pub id: String,
  pub permissions: String,
}

/// A guild member: the ids of the roles it holds.
#[derive(Debug, Clone, Deserialize)]
pub struct GuildMember {
  #[serde(default)]
  pub roles: Vec<String>,
}

/// The bot's application, whose flags carry the message-content intent.
#[derive(Debug, Clone, Deserialize)]
pub struct Application {
  pub id: String,
  pub flags: u64,
}

/// A guild the bot is in. `permissions` is the bot's bitfield as Discord writes it, a decimal string.
#[derive(Debug, Clone, Deserialize)]
pub struct Guild {
  pub id: String,
  pub name: String,
  pub permissions: String,
}

/// The Discord v10 REST wrapper: one method per API call, all of them through `request` for the headers, the error
/// mapping and the 429 retry.
#[derive(Clone)]
pub struct DiscordClient {
  http: Client,
  base_url: String,
  token: String,
}

impl DiscordClient {
  /// A client that calls `base_url` (`BASE_URL` in production) with the bot token.
  pub fn new(http: Client, base_url: String, bot_token: String) -> Self {
    Self { http, base_url, token: bot_token }
  }

  /// One Discord REST call, sent with the bot headers. It retries at most `MAX_429_RETRIES` times after a 429 wait,
  /// and answers with the decoded JSON body (None when a 2xx answer has none). Any other non-2xx answer fails with a
  /// `DiscordAPIError`.
  async fn request(
    &self,
    method: Method,
    path: &str,
    json_body: Option<Value>,
    params: &[(&str, String)],
  ) -> anyhow::Result<Option<Value>> {
    let mut url = Url::parse(&format!("{}{path}", self.base_url))?;
    if !params.is_empty() {
      url
        .query_pairs_mut()
        .extend_pairs(params.iter().map(|(name, value)| (*name, value.as_str())));
    }
    for retries in 0..=MAX_429_RETRIES {
      let mut request = self
        .http
        .request(method.clone(), url.clone())
        .timeout(REQUEST_TIMEOUT)
        .header(header::AUTHORIZATION, format!("Bot {}", self.token))
        .header(header::USER_AGENT, USER_AGENT_VALUE);
      if let Some(body) = &json_body {
        request =
          request.header(header::CONTENT_TYPE, APPLICATION_JSON).body(serde_json::to_vec(body)?);
      }
      let response = request.send().await?;
      let status = response.status();
      if status == StatusCode::TOO_MANY_REQUESTS && retries < MAX_429_RETRIES {
        let header_text = response
          .headers()
          .get(header::RETRY_AFTER)
          .and_then(|value| value.to_str().ok())
          .map(str::to_string);
        let body = response.bytes().await?;
        let wait = retry_after_seconds(&body, header_text.as_deref())?;
        let wait =
          Duration::try_from_secs_f64(wait.max(0.0)).context("retry_after is out of range")?;
        tokio::time::sleep(wait).await;
        continue;
      }
      let body = response.bytes().await?;
      if status.is_success() {
        return if body.is_empty() { Ok(None) } else { Ok(Some(serde_json::from_slice(&body)?)) };
      }
      let parsed: Option<Value> = serde_json::from_slice(&body).ok();
      let object = parsed.as_ref().and_then(Value::as_object);
      let code = object.and_then(|object| object.get("code")).and_then(Value::as_i64);
      let message = match object.and_then(|object| object.get("message")).and_then(Value::as_str) {
        Some(message) => message.to_string(),
        None => String::from_utf8_lossy(&body).into_owned(),
      };
      return Err(
        DiscordAPIError {
          method: method.to_string(),
          path: path.to_string(),
          status: status.as_u16(),
          code,
          message,
        }
        .into(),
      );
    }
    unreachable!("the last attempt returns")
  }

  /// A call whose 2xx answer must carry a body.
  async fn request_body(
    &self,
    method: Method,
    path: &str,
    json_body: Option<Value>,
    params: &[(&str, String)],
  ) -> anyhow::Result<Value> {
    self
      .request(method, path, json_body, params)
      .await?
      .with_context(|| format!("{path} answered with no body"))
  }

  /// GET /gateway/bot: the `wss:` gateway URL to connect to.
  pub async fn get_gateway_url(&self) -> anyhow::Result<String> {
    let payload = self.request_body(Method::GET, "/gateway/bot", None, &[]).await?;
    payload["url"].as_str().map(str::to_string).context("the gateway answer names no url")
  }

  /// GET /applications/@me: the bot's application, its flags included.
  pub async fn get_current_application(&self) -> anyhow::Result<Application> {
    let body = self.request_body(Method::GET, "/applications/@me", None, &[]).await?;
    Ok(serde_json::from_value(body)?)
  }

  /// GET /users/@me: the bot's own user.
  pub async fn get_current_user(&self) -> anyhow::Result<User> {
    let body = self.request_body(Method::GET, "/users/@me", None, &[]).await?;
    Ok(serde_json::from_value(body)?)
  }

  /// GET /users/@me/guilds: the guilds the bot is in.
  pub async fn list_current_user_guilds(&self) -> anyhow::Result<Vec<Guild>> {
    let body = self.request_body(Method::GET, "/users/@me/guilds", None, &[]).await?;
    Ok(serde_json::from_value(body)?)
  }

  /// GET /channels/{channel_id}: the channel object.
  pub async fn get_channel(&self, channel_id: &str) -> anyhow::Result<Channel> {
    let body =
      self.request_body(Method::GET, &format!("/channels/{channel_id}"), None, &[]).await?;
    Ok(serde_json::from_value(body)?)
  }

  /// GET /guilds/{guild_id}: the guild's id and owner.
  pub async fn get_guild(&self, guild_id: &str) -> anyhow::Result<GuildDetail> {
    let body = self.request_body(Method::GET, &format!("/guilds/{guild_id}"), None, &[]).await?;
    Ok(serde_json::from_value(body)?)
  }

  /// GET /guilds/{guild_id}/roles: every role of the guild, its `@everyone` role included.
  pub async fn get_guild_roles(&self, guild_id: &str) -> anyhow::Result<Vec<Role>> {
    let body =
      self.request_body(Method::GET, &format!("/guilds/{guild_id}/roles"), None, &[]).await?;
    Ok(serde_json::from_value(body)?)
  }

  /// GET /guilds/{guild_id}/members/{user_id}: the member. A user who is not in the guild answers 404 with code 10007.
  pub async fn get_guild_member(
    &self,
    guild_id: &str,
    user_id: &str,
  ) -> anyhow::Result<GuildMember> {
    let body = self
      .request_body(Method::GET, &format!("/guilds/{guild_id}/members/{user_id}"), None, &[])
      .await?;
    Ok(serde_json::from_value(body)?)
  }

  /// POST start-thread-from-message: a thread rooted at one message, its name cut to Discord's cap.
  pub async fn start_thread_from_message(
    &self,
    channel_id: &str,
    message_id: &str,
    name: &str,
  ) -> anyhow::Result<Channel> {
    let name: String = name.chars().take(THREAD_NAME_MAX_CHARS).collect();
    let body = json!({"name": name, "auto_archive_duration": AUTO_ARCHIVE_DURATION_MINUTES});
    let path = format!("/channels/{channel_id}/messages/{message_id}/threads");
    let answer = self.request_body(Method::POST, &path, Some(body), &[]).await?;
    Ok(serde_json::from_value(answer)?)
  }

  /// POST /users/@me/channels: the direct-message channel with `recipient_id`. Discord answers the existing one when it
  /// is already open.
  pub async fn create_dm(&self, recipient_id: &str) -> anyhow::Result<DmChannel> {
    let body = json!({"recipient_id": recipient_id});
    let answer = self.request_body(Method::POST, "/users/@me/channels", Some(body), &[]).await?;
    Ok(serde_json::from_value(answer)?)
  }

  /// A keyed direct message that notifies `operator` and nobody else, sent as a reply to `reply_to` when given. A
  /// deleted target turns it into a plain message.
  pub async fn create_direct_message(
    &self,
    channel_id: &str,
    content: &str,
    post_key: &str,
    reply_to: Option<&str>,
    operator: &str,
  ) -> anyhow::Result<Value> {
    let mut body = json!({
      "content": content,
      "allowed_mentions": {"users": [operator], "replied_user": true},
      "nonce": nonce_of(post_key),
      "enforce_nonce": true,
    });
    if let Some(reply_to) = reply_to {
      body["message_reference"] = json!({"message_id": reply_to, "fail_if_not_exists": false});
    }
    self
      .request_body(Method::POST, &format!("/channels/{channel_id}/messages"), Some(body), &[])
      .await
  }

  /// POST /channels/{channel_id}/messages: a text-only message with a stable post key for Discord's nonce
  /// deduplication. `allowed_mentions` is always `{"parse": []}`, so a reply pings nobody. Returns the created
  /// message object.
  pub async fn create_message_with_post_key(
    &self,
    channel_id: &str,
    content: &str,
    post_key: &str,
  ) -> anyhow::Result<Value> {
    let body = json!({
      "content": content,
      "allowed_mentions": {"parse": []},
      "nonce": nonce_of(post_key),
      "enforce_nonce": true,
    });
    self
      .request_body(Method::POST, &format!("/channels/{channel_id}/messages"), Some(body), &[])
      .await
  }

  /// PUT the bot's own reaction, the emoji URL-encoded, onto one message.
  pub async fn add_reaction(
    &self,
    channel_id: &str,
    message_id: &str,
    emoji: &str,
  ) -> anyhow::Result<()> {
    let path = reaction_path(channel_id, message_id, emoji);
    self.request(Method::PUT, &path, None, &[]).await?;
    Ok(())
  }

  /// DELETE the bot's own reaction, the emoji URL-encoded, from one message.
  pub async fn remove_own_reaction(
    &self,
    channel_id: &str,
    message_id: &str,
    emoji: &str,
  ) -> anyhow::Result<()> {
    let path = reaction_path(channel_id, message_id, emoji);
    self.request(Method::DELETE, &path, None, &[]).await?;
    Ok(())
  }

  /// GET /channels/{channel_id}/messages/{message_id}: one message.
  pub async fn get_message(&self, channel_id: &str, message_id: &str) -> anyhow::Result<Message> {
    let body = self
      .request_body(
        Method::GET,
        &format!("/channels/{channel_id}/messages/{message_id}"),
        None,
        &[],
      )
      .await?;
    Ok(serde_json::from_value(body)?)
  }

  /// GET /channels/{channel_id}/messages with `after` and `limit`, sorted oldest first by integer id. Discord answers
  /// newest first.
  pub async fn get_messages(
    &self,
    channel_id: &str,
    after: Option<&str>,
    limit: usize,
  ) -> anyhow::Result<Vec<Message>> {
    let mut params = vec![("limit", limit.to_string())];
    if let Some(after) = after {
      params.push(("after", after.to_string()));
    }
    let body = self
      .request_body(Method::GET, &format!("/channels/{channel_id}/messages"), None, &params)
      .await?;
    let mut messages: Vec<Message> = serde_json::from_value(body)?;
    messages.sort_by_key(|message| snowflake_key(&message.id));
    Ok(messages)
  }

  /// Every message of one channel sent after `after`, oldest first, read 100 at a time: a page shorter than the limit
  /// ends the read.
  pub async fn messages_after(
    &self,
    channel_id: &str,
    after: &str,
  ) -> anyhow::Result<Vec<Message>> {
    let mut messages = Vec::new();
    let mut after = after.to_string();
    loop {
      let page = self.get_messages(channel_id, Some(&after), MESSAGE_PAGE_LIMIT).await?;
      let short = page.len() < MESSAGE_PAGE_LIMIT;
      if let Some(last) = page.last() {
        after = last.id.clone();
      }
      messages.extend(page);
      if short {
        return Ok(messages);
      }
    }
  }

  /// Every message of one channel, oldest first.
  pub async fn all_messages(&self, channel_id: &str) -> anyhow::Result<Vec<Message>> {
    self.messages_after(channel_id, "0").await
  }
}

/// The nonce a keyed post is sent with: the first 25 hex digits of its key's SHA-256. Discord echoes it on the gateway's
/// `MESSAGE_CREATE` for the post, so the listener finds the post record a reply wrote before sending.
pub fn nonce_of(post_key: &str) -> String {
  charliebot_core::text_repr::sha256_hex(post_key)[..25].to_string()
}

/// Whether a channel type is a thread: announcement, public or private.
pub fn is_thread_kind(kind: i64) -> bool {
  matches!(kind, 10..=12)
}

/// The refusal a failed Discord call maps to: 502 with the API error's text, or the unhandled failure (500) for any
/// other error.
pub(crate) fn discord_failure(error: anyhow::Error) -> ThreadReplyError {
  match error.downcast::<DiscordAPIError>() {
    Ok(api) => ThreadReplyError::refused(StatusCode::BAD_GATEWAY, api.to_string()),
    Err(other) => ThreadReplyError::failure(other),
  }
}

/// Whether a failed call answered 404, so the object it names does not exist.
pub fn is_not_found(error: &anyhow::Error) -> bool {
  error
    .downcast_ref::<DiscordAPIError>()
    .is_some_and(|error| error.status == StatusCode::NOT_FOUND.as_u16())
}

/// The reaction path of one message, the emoji percent-encoded with the safe set above.
fn reaction_path(channel_id: &str, message_id: &str, emoji: &str) -> String {
  let emoji = utf8_percent_encode(emoji, QUOTE_SET);
  format!("/channels/{channel_id}/messages/{message_id}/reactions/{emoji}/@me")
}

#[cfg(test)]
mod tests;
