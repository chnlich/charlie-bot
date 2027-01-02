//! Slack Web API calls used by the Socket Mode listener and the shared thread adapter.

use std::collections::HashMap;
use std::fmt::{Display, Formatter};
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use charliebot_compat::http_client::{self, Settings};
use charliebot_compat::mimetypes_table::{APPLICATION_JSON, APPLICATION_OCTET_STREAM};
use charliebot_core::credentials::{BOT_TOKEN_FIELD, CredentialValue, Unreadable};
use charliebot_core::event_types::BOT_ID;
use charliebot_core::headers::FORM_URLENCODED;
use charliebot_core::text_repr;
use charliebot_services::FeatureContext;
use http::Method;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::{Client, RequestBuilder, Response, Url};
use serde_json::{Value, json};
use tokio::fs::File;
use tokio::sync::OnceCell;

pub(crate) const API_BASE: &str = "https://slack.com/api/";

// The shared HTTP client's timeout. Every Web API call takes it.
const HTTP_TIMEOUT: Duration = Duration::from_secs(5);
// A picture's bytes take longer than a Web API call to send, so their upload takes this longer timeout.
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(300);

/// What a `conversations.info` payload names.
pub(crate) enum Conversation<'a> {
  /// A direct message, by the other member's user id.
  Dm(&'a str),
  /// A channel, by its name.
  Channel(&'a str),
}

pub(crate) fn conversation(payload: &Value) -> Option<Conversation<'_>> {
  if let Some(user) = payload.pointer("/channel/user").and_then(Value::as_str) {
    return Some(Conversation::Dm(user));
  }
  payload.pointer("/channel/name").and_then(Value::as_str).map(Conversation::Channel)
}

/// How a direct message with `person` is named.
pub(crate) fn dm_with(person: &str) -> String {
  format!("DM with {person}")
}

// The Slack Web API method names. A call site and the user-token allow-list read the name from here, so a renamed
// method reaches the call, the call's error text and the allow-list together.
pub(crate) const AUTH_TEST: &str = "auth.test";
pub(crate) const APPS_CONNECTIONS_OPEN: &str = "apps.connections.open";
pub(crate) const CHAT_DELETE: &str = "chat.delete";
pub(crate) const CHAT_GET_PERMALINK: &str = "chat.getPermalink";
pub(crate) const CHAT_POST_MESSAGE: &str = "chat.postMessage";
pub(crate) const CONVERSATIONS_HISTORY: &str = "conversations.history";
pub(crate) const CONVERSATIONS_INFO: &str = "conversations.info";
pub(crate) const CONVERSATIONS_LIST: &str = "conversations.list";
pub(crate) const CONVERSATIONS_MEMBERS: &str = "conversations.members";
pub(crate) const CONVERSATIONS_OPEN: &str = "conversations.open";
pub(crate) const CONVERSATIONS_REPLIES: &str = "conversations.replies";
pub(crate) const FILES_COMPLETE_UPLOAD_EXTERNAL: &str = "files.completeUploadExternal";
pub(crate) const FILES_GET_UPLOAD_URL_EXTERNAL: &str = "files.getUploadURLExternal";
pub(crate) const REACTIONS_ADD: &str = "reactions.add";
pub(crate) const REACTIONS_REMOVE: &str = "reactions.remove";
pub(crate) const SEARCH_MESSAGES: &str = "search.messages";
pub(crate) const USERGROUPS_LIST: &str = "usergroups.list";
pub(crate) const USERS_INFO: &str = "users.info";
pub(crate) const USERS_LIST: &str = "users.list";

// The Slack Web API field names. `channel` is the channel a call addresses and `text` is the message text.
// `users` names the group a conversation opens for. The client and the draft sender both build these bodies, so both
// read the names from here.
// `thread_ts` makes a post a reply. Inbound events and this API's payloads carry the name. The stored thread origin
// spells its own key in `metadata::STORED_THREAD_TS`, with the same bytes.
pub(crate) const CHANNEL: &str = "channel";
pub(crate) const USER: &str = "user";
pub(crate) const TEXT: &str = "text";
pub(crate) const THREAD_TS: &str = "thread_ts";
pub(crate) const USERS: &str = "users";

/// The Slack Web API wrapper.
pub struct SlackClient {
  http: Client,
  api_base: String,
  bot_token: String,
  // Only the listener sends it, so one that cannot be read fails the connection and no send.
  app_token: Result<String, Unreadable>,
  // The operator's own token. Only a user's name read (`resolve_user_name`) sends it, and the bot token sends it nothing.
  user_token: Result<Option<String>, Unreadable>,
  channel_name_cache: Mutex<HashMap<String, Option<String>>>,
  user_name_cache: Mutex<HashMap<String, String>>,
  bot_identity: OnceCell<Value>,
}

impl SlackClient {
  /// The process client, built from the current feature credentials.
  pub fn from_features(features: &FeatureContext) -> Result<Self> {
    let credentials = features.credentials.get().context("load Slack credentials")?;
    let app_token = crate::platforms::slack::config::credential_value(
      &credentials,
      crate::platforms::slack::config::APP_TOKEN_FIELD,
    )
    .map(|value| value.map(CredentialValue::value_str).unwrap_or_default());
    let user_token = crate::platforms::slack::config::credential_value(
      &credentials,
      crate::platforms::slack::config::USER_TOKEN_FIELD,
    )
    .map(|value| value.map(CredentialValue::value_str));
    let api_base = features
      .hooks
      .api_base_override(crate::platforms::slack::config::NAME)
      .unwrap_or(API_BASE)
      .to_string();
    let mut client = Self::with_client(
      http_client::client(&Settings::from_env())?,
      crate::platforms::slack::config::require_credential(&credentials, BOT_TOKEN_FIELD)?,
      String::new(),
      None,
      api_base,
    );
    client.app_token = app_token;
    // Only a name read sends the user token, so one that cannot be read fails that read and nothing else.
    client.user_token = user_token;
    Ok(client)
  }

  pub(crate) fn with_client(
    http: Client,
    bot_token: String,
    app_token: String,
    user_token: Option<String>,
    api_base: String,
  ) -> Self {
    Self {
      http,
      api_base,
      bot_token,
      app_token: Ok(app_token),
      user_token: Ok(user_token),
      channel_name_cache: Mutex::new(HashMap::new()),
      user_name_cache: Mutex::new(HashMap::new()),
      bot_identity: OnceCell::new(),
    }
  }

  /// The Socket Mode URL, from a POST of `apps.connections.open`.
  pub(crate) async fn open_connection(&self) -> Result<String> {
    let app_token = self.app_token.as_ref().map_err(Clone::clone)?;
    let payload = checked_payload(
      self.request(Method::POST, APPS_CONNECTIONS_OPEN, app_token).send().await?,
      APPS_CONNECTIONS_OPEN,
    )
    .await?;
    payload
      .get("url")
      .and_then(Value::as_str)
      .map(str::to_string)
      .context(format!("{APPS_CONNECTIONS_OPEN} response has no string url"))
  }

  /// Slack's response payload to a POST of one reply in the thread `thread_ts`, or of a new top-level message without
  /// one; its `ts` is the message's id. The post carries the key it is found by and the session that posts it, so a
  /// listened place skips that session's own posts (`own_post_session`).
  pub(crate) async fn post_message<'a>(
    &self,
    channel: &str,
    text: &str,
    thread_ts: impl Into<Option<&'a str>>,
    post_key: &str,
    session_id: &str,
  ) -> Result<Value> {
    let mut body = json!({
      (CHANNEL): channel,
      (TEXT): text,
      "metadata": {"event_type": "charliebot_post", "event_payload": {"key": post_key, "session_id": session_id}},
    });
    if let Some(thread_ts) = thread_ts.into() {
      body[THREAD_TS] = json!(thread_ts);
    }
    let response = self.json_request(CHAT_POST_MESSAGE, &self.bot_token, body)?.send().await?;
    checked_payload(response, CHAT_POST_MESSAGE).await
  }

  /// Deletes one of the bot's own messages in `channel`, by its timestamp. Slack refuses a delete of another author's
  /// message.
  pub(crate) async fn delete_message(&self, channel: &str, ts: &str) -> Result<Value> {
    let body = json!({(CHANNEL): channel, "ts": ts});
    let response = self.json_request(CHAT_DELETE, &self.bot_token, body)?.send().await?;
    checked_payload(response, CHAT_DELETE).await
  }

  /// The direct-message channel the bot shares with `user`, opened or found by `conversations.open`: Slack answers
  /// the existing channel when one exists, so the read creates nothing.
  pub(crate) async fn open_dm(&self, user: &str) -> Result<String> {
    let body = json!({(USERS): user});
    let response = self.json_request(CONVERSATIONS_OPEN, &self.bot_token, body)?.send().await?;
    let payload = checked_payload(response, CONVERSATIONS_OPEN).await?;
    payload
      .pointer("/channel/id")
      .and_then(Value::as_str)
      .map(str::to_string)
      .with_context(|| format!("{CONVERSATIONS_OPEN} response has no channel id"))
  }

  /// The message timestamp, from a POST of one bot DM.
  pub(crate) async fn post_dm(&self, channel: &str, text: &str) -> Result<String> {
    let body = json!({
      (CHANNEL): channel,
      (TEXT): text,
    });
    let response = self.json_request(CHAT_POST_MESSAGE, &self.bot_token, body)?.send().await?;
    let payload = checked_payload(response, CHAT_POST_MESSAGE).await?;
    let ts = payload
      .get("ts")
      .or_else(|| payload.pointer("/message/ts"))
      .and_then(Value::as_str)
      .unwrap_or_default()
      .to_string();
    Ok(ts)
  }

  /// The link Slack gives the message `ts` of `channel` (`chat.getPermalink`).
  pub(crate) async fn get_permalink(&self, channel: &str, ts: &str) -> Result<String> {
    let mut url = Url::parse(&format!("{}{CHAT_GET_PERMALINK}", self.api_base))?;
    url.query_pairs_mut().append_pair(CHANNEL, channel).append_pair("message_ts", ts);
    let response = self.request_url(Method::GET, url.as_str(), &self.bot_token).send().await?;
    let payload = checked_payload(response, CHAT_GET_PERMALINK).await?;
    payload
      .get("permalink")
      .and_then(Value::as_str)
      .map(str::to_string)
      .with_context(|| format!("{CHAT_GET_PERMALINK} response has no permalink"))
  }

  /// The newest message in `channel`'s top-level posts, as `conversations.history` names it, or None for a channel with
  /// no posts.
  pub(crate) async fn get_channel_newest(&self, channel: &str) -> Result<Option<String>> {
    let mut url = Url::parse(&format!("{}{CONVERSATIONS_HISTORY}", self.api_base))?;
    url.query_pairs_mut().append_pair(CHANNEL, channel).append_pair("limit", "1");
    let response = self.request_url(Method::GET, url.as_str(), &self.bot_token).send().await?;
    let payload = checked_payload(response, CONVERSATIONS_HISTORY).await?;
    let messages = payload
      .get("messages")
      .and_then(Value::as_array)
      .context(format!("{CONVERSATIONS_HISTORY} response has no messages list"))?;
    Ok(
      messages
        .first()
        .and_then(|message| message.get("ts"))
        .and_then(Value::as_str)
        .map(str::to_string),
    )
  }

  /// The authenticated bot identity, which recognizes its metadata-keyed posts.
  pub(crate) async fn auth_test(&self) -> Result<Value> {
    let response = self.request(Method::POST, AUTH_TEST, &self.bot_token).send().await?;
    checked_payload(response, AUTH_TEST).await
  }

  /// The bot's identity from `auth_test`, read once and kept for the client's life: every listener event reads it.
  pub(crate) async fn bot_identity(&self) -> Result<&Value> {
    self.bot_identity.get_or_try_init(|| self.auth_test()).await
  }

  /// The summon's `eyes` reaction, added through `reactions.add`.
  pub(crate) async fn add_reaction(&self, channel: &str, name: &str, ts: &str) -> Result<Value> {
    let body = json!({(CHANNEL): channel, "name": name, "timestamp": ts});
    let response = self.json_request(REACTIONS_ADD, &self.bot_token, body)?.send().await?;
    checked_payload(response, REACTIONS_ADD).await
  }

  /// The summon reaction's removal. `no_reaction` already means the desired state.
  pub(crate) async fn remove_reaction(&self, channel: &str, name: &str, ts: &str) -> Result<Value> {
    let body = json!({(CHANNEL): channel, "name": name, "timestamp": ts});
    let response = self.json_request(REACTIONS_REMOVE, &self.bot_token, body)?.send().await?;
    let payload = response_json(response).await?;
    if !payload.get("ok").is_some_and(text_repr::is_truthy)
      && payload.get("error").and_then(Value::as_str) != Some("no_reaction")
    {
      bail!("{REACTIONS_REMOVE} failed: {}", text_repr::value_str(&payload));
    }
    Ok(payload)
  }

  /// The channel's top-level messages posted after `oldest`, in Slack's newest-first order, read page by page
  /// (`conversations.history`). Each top-level message names its thread's `reply_count`.
  pub(crate) async fn get_channel_history(
    &self,
    channel: &str,
    oldest: &str,
  ) -> Result<Vec<Value>> {
    self
      .message_pages(
        CONVERSATIONS_HISTORY,
        &[(CHANNEL, channel), ("oldest", oldest), ("limit", "200")],
      )
      .await
  }

  /// One thread's messages, in Slack order.
  pub(crate) async fn get_thread_replies(
    &self,
    channel: &str,
    thread_ts: &str,
  ) -> Result<Vec<Value>> {
    self
      .message_pages(
        CONVERSATIONS_REPLIES,
        &[
          (CHANNEL, channel),
          ("ts", thread_ts),
          ("include_all_metadata", "true"),
          ("limit", "100"),
        ],
      )
      .await
  }

  /// Every `messages` entry of the `method` read, page by page in cursor order.
  async fn message_pages(&self, method: &str, params: &[(&str, &str)]) -> Result<Vec<Value>> {
    let mut messages = Vec::new();
    let mut cursor = None;
    loop {
      let mut url = Url::parse(&format!("{}{method}", self.api_base))?;
      {
        let mut query = url.query_pairs_mut();
        query.extend_pairs(params);
        if let Some(cursor) = cursor.as_deref() {
          query.append_pair("cursor", cursor);
        }
      }
      let response = self.request_url(Method::GET, url.as_str(), &self.bot_token).send().await?;
      let payload = checked_payload(response, method).await?;
      messages.extend(
        payload
          .get("messages")
          .and_then(Value::as_array)
          .context(format!("{method} response has no messages list"))?
          .iter()
          .cloned(),
      );
      cursor = payload
        .pointer("/response_metadata/next_cursor")
        .and_then(Value::as_str)
        .filter(|cursor| !cursor.is_empty())
        .map(str::to_string);
      if cursor.is_none() {
        return Ok(messages);
      }
    }
  }

  /// Whether one of `ids` is a member of `channel`. A missing `mpim:read` scope fails the read, as any other Slack error
  /// does.
  pub(crate) async fn channel_has_member(&self, channel: &str, ids: &[String]) -> Result<bool> {
    match self.channel_has_member_status(channel, ids).await? {
      MemberCheck::Member => Ok(true),
      MemberCheck::NotMember => Ok(false),
      MemberCheck::MissingMpimScope => {
        bail!("{CONVERSATIONS_MEMBERS} failed: missing_scope, needed mpim:read")
      }
    }
  }

  /// The membership verdict of `channel` for `ids`. The member pages are read in cursor order until one is found or the
  /// pages end (`conversations.members`). A failed page reports `MissingMpimScope` only when Slack names the missing
  /// `mpim:read` scope; any other failure is an error.
  pub(crate) async fn channel_has_member_status(
    &self,
    channel: &str,
    ids: &[String],
  ) -> Result<MemberCheck> {
    let mut cursor = None;
    loop {
      let payload = self.members_page(channel, cursor.as_deref()).await?;
      if !payload.get("ok").is_some_and(text_repr::is_truthy) {
        if lacks_mpim_read(&payload) {
          return Ok(MemberCheck::MissingMpimScope);
        }
        bail!("{CONVERSATIONS_MEMBERS} failed: {}", text_repr::value_str(&payload));
      }
      let members = page_members(&payload)?;
      if members.iter().filter_map(Value::as_str).any(|member| ids.iter().any(|id| id == member)) {
        return Ok(MemberCheck::Member);
      }
      cursor = next_cursor(&payload);
      if cursor.is_none() {
        return Ok(MemberCheck::NotMember);
      }
    }
  }

  /// Every member id of `channel`, read through all the member pages (`conversations.members`). A failed page fails the
  /// read: a list with a page missing is never taken for the whole membership.
  pub(crate) async fn channel_members(&self, channel: &str) -> Result<Vec<String>> {
    let mut members = Vec::new();
    let mut cursor = None;
    loop {
      let payload = self.members_page(channel, cursor.as_deref()).await?;
      if !payload.get("ok").is_some_and(text_repr::is_truthy) {
        bail!("{CONVERSATIONS_MEMBERS} failed: {}", text_repr::value_str(&payload));
      }
      for member in page_members(&payload)? {
        let id = member
          .as_str()
          .context(format!("{CONVERSATIONS_MEMBERS} lists a member that is not an id"))?;
        members.push(id.to_string());
      }
      cursor = next_cursor(&payload);
      if cursor.is_none() {
        return Ok(members);
      }
    }
  }

  /// One `conversations.members` page of `channel` from `cursor` on, as Slack answered it: the payload's `ok` decides
  /// the caller's reading.
  async fn members_page(&self, channel: &str, cursor: Option<&str>) -> Result<Value> {
    let mut url = Url::parse(&format!("{}{CONVERSATIONS_MEMBERS}", self.api_base))?;
    {
      let mut query = url.query_pairs_mut();
      query.append_pair(CHANNEL, channel).append_pair("limit", "100");
      if let Some(cursor) = cursor {
        query.append_pair("cursor", cursor);
      }
    }
    let response = self.request_url(Method::GET, url.as_str(), &self.bot_token).send().await?;
    response_json(response).await
  }

  /// How a listener's label names a conversation: `#name` or `DM with <name>`, else `#<id>` when a name cannot be
  /// read.
  pub(crate) async fn conversation_label(&self, channel_id: &str) -> String {
    self.get_conversation_name(channel_id).await.unwrap_or_else(|| format!("#{channel_id}"))
  }

  /// The cached conversation name or a fresh lookup. A failed lookup is logged in the two classes the listener watches.
  async fn get_conversation_name(&self, channel_id: &str) -> Option<String> {
    if let Some(name) = self
      .channel_name_cache
      .lock()
      .expect("the Slack channel-name cache is never poisoned")
      .get(channel_id)
    {
      return name.clone();
    }

    let resolved = self.resolve_conversation_name(channel_id).await;
    let name = match resolved {
      Ok(Some(name)) => Some(name),
      Ok(None) => None,
      Err(error) => {
        tracing::warn!(event = "slack_channel_name_resolve_failed", channel = channel_id, error = %error);
        None
      }
    };
    self
      .channel_name_cache
      .lock()
      .expect("the Slack channel-name cache is never poisoned")
      .insert(channel_id.to_string(), name.clone());
    name
  }

  /// The name a Slack user goes by: the display name the user's profile carries, else the real name, else the id. A
  /// failed lookup is logged and answers the id, as a channel's name does; only a resolved name is cached.
  pub(crate) async fn get_user_name(&self, user_id: &str) -> String {
    if let Some(name) =
      self.user_name_cache.lock().expect("the Slack user-name cache is never poisoned").get(user_id)
    {
      return name.clone();
    }
    match self.resolve_user_name(user_id).await {
      Ok(Some(name)) => {
        self
          .user_name_cache
          .lock()
          .expect("the Slack user-name cache is never poisoned")
          .insert(user_id.to_string(), name.clone());
        name
      }
      Ok(None) => user_id.to_string(),
      Err(error) => {
        tracing::warn!(event = "slack_user_name_resolve_failed", user = user_id, error = %error);
        user_id.to_string()
      }
    }
  }

  async fn resolve_user_name(&self, user_id: &str) -> Result<Option<String>> {
    let mut url = Url::parse(&format!("{}{USERS_INFO}", self.api_base))?;
    url.query_pairs_mut().append_pair(USER, user_id);
    // A configured user token reads the name, since a bot token often lacks `users:read`. An empty one is absent,
    // and then the bot reads it.
    let user_token = self.user_token.as_ref().map_err(Clone::clone)?;
    let token = user_token.as_deref().filter(|token| !token.is_empty()).unwrap_or(&self.bot_token);
    let response = self.request_url(Method::GET, url.as_str(), token).send().await?;
    let payload = response_json(response).await?;
    if !payload.get("ok").is_some_and(text_repr::is_truthy) {
      tracing::warn!(event = "slack_user_name_unresolved", user = user_id, error = ?payload.get("error"));
      return Ok(None);
    }
    let profile = payload.pointer("/user/profile");
    let name = ["display_name", "real_name"].into_iter().find_map(|field| {
      profile
        .and_then(|profile| profile.get(field))
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
    });
    Ok(name.map(str::to_string))
  }

  async fn resolve_conversation_name(&self, channel_id: &str) -> Result<Option<String>> {
    let mut url = Url::parse(&format!("{}{CONVERSATIONS_INFO}", self.api_base))?;
    url.query_pairs_mut().append_pair(CHANNEL, channel_id);
    let response = self.request_url(Method::GET, url.as_str(), &self.bot_token).send().await?;
    let payload = response_json(response).await?;
    if !payload.get("ok").is_some_and(text_repr::is_truthy) {
      tracing::warn!(
        event = "slack_channel_name_unresolved",
        channel = channel_id,
        error = ?payload.get("error"),
      );
      return Ok(None);
    }
    match conversation(&payload)
      .with_context(|| format!("{CONVERSATIONS_INFO} response has no channel.name"))?
    {
      Conversation::Dm(user) => Ok(self.resolve_user_name(user).await?.as_deref().map(dm_with)),
      Conversation::Channel(name) => Ok(Some(format!("#{name}"))),
    }
  }

  /// The `channel` object that `conversations.info` answers the bot.
  pub(crate) async fn channel_info(&self, channel: &str) -> Result<Value> {
    let mut url = Url::parse(&format!("{}{CONVERSATIONS_INFO}", self.api_base))?;
    url.query_pairs_mut().append_pair(CHANNEL, channel);
    let response = self.request_url(Method::GET, url.as_str(), &self.bot_token).send().await?;
    let mut payload = checked_payload(response, CONVERSATIONS_INFO).await?;
    Ok(payload["channel"].take())
  }

  /// Uploads one picture through Slack's external upload flow and returns the file id that `complete_upload` shares. The
  /// bot asks for an upload URL, the picture's bytes go to that URL, and the bot's token is not sent with the bytes.
  pub(crate) async fn upload_file(&self, path: &Path) -> Result<String> {
    let file =
      File::open(path).await.with_context(|| format!("open picture {}", path.display()))?;
    let length = file.metadata().await?.len().to_string();
    let filename = path.file_name().context("the picture path names no file")?.to_string_lossy();
    let ticket = checked_payload(
      self
        .form_request(
          FILES_GET_UPLOAD_URL_EXTERNAL,
          form_body(&[("filename", filename.as_ref()), ("length", length.as_str())]),
        )
        .send()
        .await?,
      FILES_GET_UPLOAD_URL_EXTERNAL,
    )
    .await?;
    let upload_url = payload_text(&ticket, "upload_url")?;
    let file_id = payload_text(&ticket, "file_id")?.to_string();
    self
      .http
      .post(upload_url)
      .header(http::header::CONTENT_TYPE, APPLICATION_OCTET_STREAM)
      .header(http::header::CONTENT_LENGTH, length.as_str())
      .body(file)
      .timeout(UPLOAD_TIMEOUT)
      .send()
      .await?
      .error_for_status()
      .with_context(|| format!("upload picture {}", path.display()))?;
    Ok(file_id)
  }

  /// Shares the uploaded files into the thread `thread_ts` of `channel` as one file message, and returns each file's
  /// permalink. `thread_ts` is the thread's parent message, which Slack requires for a file in a thread.
  pub(crate) async fn complete_upload(
    &self,
    channel: &str,
    thread_ts: &str,
    file_ids: &[String],
  ) -> Result<Vec<String>> {
    let files: Vec<Value> = file_ids.iter().map(|id| json!({"id": id})).collect();
    let files = Value::Array(files).to_string();
    let body =
      form_body(&[("files", files.as_str()), ("channel_id", channel), (THREAD_TS, thread_ts)]);
    let payload = checked_payload(
      self.form_request(FILES_COMPLETE_UPLOAD_EXTERNAL, body).send().await?,
      FILES_COMPLETE_UPLOAD_EXTERNAL,
    )
    .await?;
    payload
      .get("files")
      .and_then(Value::as_array)
      .context(format!("{FILES_COMPLETE_UPLOAD_EXTERNAL} response has no files list"))?
      .iter()
      .map(|file| {
        file
          .get("permalink")
          .and_then(Value::as_str)
          .map(str::to_string)
          .context(format!("{FILES_COMPLETE_UPLOAD_EXTERNAL} response file has no permalink"))
      })
      .collect()
  }

  fn request(&self, method: Method, path: &str, token: &str) -> RequestBuilder {
    self.request_url(method, &format!("{}{path}", self.api_base), token)
  }

  /// A form-encoded POST with the bot token, the body the `form_body` of its fields.
  fn form_request(&self, path: &str, body: String) -> RequestBuilder {
    self
      .request(Method::POST, path, &self.bot_token)
      .header(http::header::CONTENT_TYPE, FORM_URLENCODED)
      .body(body)
  }

  fn request_url(&self, method: Method, url: &str, token: &str) -> RequestBuilder {
    self.http.request(method, url).bearer_auth(token).timeout(HTTP_TIMEOUT)
  }

  fn json_request(&self, path: &str, token: &str, body: Value) -> Result<RequestBuilder> {
    Ok(
      self
        .request(Method::POST, path, token)
        .header(http::header::CONTENT_TYPE, APPLICATION_JSON)
        .body(serde_json::to_vec(&body)?),
    )
  }
}

/// The verdict of a channel's member check: one of the listed ids is a member, none is, or the token lacks the scope that
/// a multi-person group's member list needs (`mpim:read`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MemberCheck {
  Member,
  NotMember,
  MissingMpimScope,
}

/// Keep explicit bot posts and unattributed app posts marked. An app posting for a known
/// person counts as that person unless the account belongs to an operator.
pub(crate) fn bot_marker(message: &Value, operators: &[impl AsRef<str>]) -> Option<String> {
  let id = |field: &str| message.get(field).and_then(Value::as_str).map(str::to_string);
  id(BOT_ID).or_else(|| {
    if message.get("subtype").and_then(Value::as_str) == Some("bot_message") {
      return Some("bot_message".to_string());
    }
    if let Some(user) = message.get(USER).and_then(Value::as_str)
      && !operators.iter().any(|operator| operator.as_ref() == user)
    {
      return None;
    }
    id("app_id").or_else(|| {
      message.get("app_attribution").filter(|value| !value.is_null()).map(|_| "app".to_string())
    })
  })
}

/// The name that a bot's message carries in its payload: `bot_profile.name`, else `username`. None when the payload
/// names neither, so the message's sender is its bot id.
pub(crate) fn bot_name(message: &Value) -> Option<String> {
  message
    .get("bot_profile")
    .and_then(|profile| profile.get("name"))
    .and_then(Value::as_str)
    .filter(|name| !name.is_empty())
    .or_else(|| message.get("username").and_then(Value::as_str).filter(|name| !name.is_empty()))
    .map(str::to_string)
}

/// The member list of a `conversations.members` page. A page without one is an error.
fn page_members(payload: &Value) -> Result<&[Value]> {
  payload
    .get("members")
    .and_then(Value::as_array)
    .map(Vec::as_slice)
    .context(format!("{CONVERSATIONS_MEMBERS} response has no members list"))
}

/// The cursor of a paged method's next page, or `None` after the last one.
pub(crate) fn next_cursor(payload: &Value) -> Option<String> {
  payload
    .pointer("/response_metadata/next_cursor")
    .and_then(Value::as_str)
    .filter(|cursor| !cursor.is_empty())
    .map(str::to_string)
}

/// Whether a failed Slack payload names the missing `mpim:read` scope: `error` is `missing_scope` and the comma-separated
/// `needed` list names `mpim:read`.
fn lacks_mpim_read(payload: &Value) -> bool {
  payload.get("error").and_then(Value::as_str) == Some("missing_scope")
    && payload
      .get("needed")
      .and_then(Value::as_str)
      .is_some_and(|needed| needed.split(',').any(|scope| scope.trim() == "mpim:read"))
}

/// A form body of `pairs`, each name and value percent-encoded.
fn form_body(pairs: &[(&str, &str)]) -> String {
  pairs
    .iter()
    .map(|(name, value)| {
      format!(
        "{}={}",
        utf8_percent_encode(name, NON_ALPHANUMERIC),
        utf8_percent_encode(value, NON_ALPHANUMERIC)
      )
    })
    .collect::<Vec<_>>()
    .join("&")
}

/// The string field `field` of an upload-URL response.
fn payload_text<'a>(payload: &'a Value, field: &str) -> Result<&'a str> {
  payload
    .get(field)
    .and_then(Value::as_str)
    .context(format!("{FILES_GET_UPLOAD_URL_EXTERNAL} response has no string {field}"))
}

pub(crate) async fn checked_payload(response: Response, method: &str) -> Result<Value> {
  let payload = response_json(response).await?;
  if !payload.get("ok").is_some_and(text_repr::is_truthy) {
    let code = payload.get("error").and_then(Value::as_str).unwrap_or_default().to_string();
    let detail = format!("{method} failed: {}", text_repr::value_str(&payload));
    return Err(SlackRefusal { code, detail }.into());
  }
  Ok(payload)
}

/// A Web API answer with `ok: false`: `code` is its `error` field, by which a caller tells a lasting refusal from a
/// passing one.
#[derive(Debug)]
pub(crate) struct SlackRefusal {
  pub(crate) code: String,
  detail: String,
}

impl Display for SlackRefusal {
  fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
    f.write_str(&self.detail)
  }
}

impl std::error::Error for SlackRefusal {}

async fn response_json(response: Response) -> Result<Value> {
  let response = response.error_for_status()?;
  let bytes = response.bytes().await?;
  serde_json::from_slice(&bytes).context("Slack Web API response is not JSON")
}

#[cfg(test)]
mod tests {
  use charliebot_compat::http_client::{self, Settings};

  use super::SlackClient;
  use crate::platforms::slack::test_support::{FakeApi, Home};

  #[tokio::test]
  async fn an_empty_user_token_reads_the_name_with_the_bot_token() {
    let api = FakeApi::start(&[]).await;
    api.set_user_display_name("U_DANA", "Dana Park");
    let http = http_client::client(&Settings {
      https_proxy: None,
      no_proxy: Some("127.0.0.1,localhost".to_string()),
      cert_file: None,
    })
    .expect("the local Slack test HTTP client builds");
    let client = SlackClient::with_client(
      http,
      "synthetic-bot".to_string(),
      "synthetic-app".to_string(),
      Some(String::new()),
      api.endpoint.clone(),
    );
    // The fake answers `missing_scope` to the bot token and a name to any other token. An empty user token read as
    // present would send an empty bearer and get the name; read as absent, the bot token gets the id back.
    assert_eq!(client.get_user_name("U_DANA").await, "U_DANA");
  }

  #[tokio::test]
  async fn an_unreadable_app_token_fails_the_connection_and_no_send() {
    let api = FakeApi::start(&[]).await;
    let home = Home::with_credentials(
      &api,
      "slack:\n  bot_token: synthetic-bot\n  app_token: op://Vault/Slack/app\n",
    );
    let client = SlackClient::from_features(&home.features).expect("the client builds");

    client.post_dm("U_TEST_USER", "Approval needed").await.expect("DM sends");

    let error = client.open_connection().await.unwrap_err().to_string();
    assert!(error.starts_with("credentials.slack.app_token: "), "{error}");
  }

  #[tokio::test]
  async fn post_dm_sends_chat_post_message_with_channel_and_text() {
    let api = FakeApi::start(&[]).await;
    let ts = api.client.post_dm("U_TEST_USER", "Approval needed").await.expect("DM sends");
    assert!(!ts.is_empty());
    let calls = api.calls();
    let post_call = calls
      .iter()
      .find(|(m, p, _)| m == "POST" && p == "/api/chat.postMessage")
      .expect("postMessage called");
    assert_eq!(post_call.2["channel"], "U_TEST_USER");
    assert_eq!(post_call.2["text"], "Approval needed");
  }
}

#[cfg(test)]
mod mpim_scope_tests {
  use serde_json::json;

  use super::lacks_mpim_read;

  #[test]
  fn only_a_missing_mpim_read_scope_in_the_needed_list_falls_back() {
    assert!(lacks_mpim_read(
      &json!({"ok": false, "error": "missing_scope", "needed": "channels:read,mpim:read"})
    ));
    assert!(lacks_mpim_read(
      &json!({"ok": false, "error": "missing_scope", "needed": "channels:read, mpim:read"})
    ));
    assert!(!lacks_mpim_read(
      &json!({"ok": false, "error": "missing_scope", "needed": "channels:read"})
    ));
    assert!(!lacks_mpim_read(&json!({"ok": false, "error": "channel_not_found"})));
  }
}
