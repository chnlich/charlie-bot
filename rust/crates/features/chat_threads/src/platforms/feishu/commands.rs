//! The Feishu server-side commands behind `charliebot feishu read`, `download` and `check`.
//!
//! A default read pages the session's topic and acks its unread messages. Group chat and topic reads are read-only and
//! use the session origin's chat id. Downloads accept any message in that group.

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use crate::listener::arrival;
use crate::listener::reply_list;
use crate::thread_base::ThreadAdapter;
use crate::thread_entry::{self, ThreadMessage, ThreadReplyError};
use crate::thread_read::{self, ThreadRead};
use anyhow::{Context, bail};
use axum::http::StatusCode;
use charliebot_core::paths;
use charliebot_core::str_methods;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::platforms::feishu::adapter::{
  Bot, FeishuThreadAdapter, api_failure, message_id_of, thread_message,
};
use crate::platforms::feishu::client::{FeishuClient, PAGE_SIZE};
use crate::platforms::feishu::config::FeishuConfig;
use crate::platforms::feishu::fields::{BOT, BOT_NAME, CHAT_ID, MEMBERS, MESSAGE_ID, ROOT_ID};
use crate::platforms::feishu::metadata::FeishuOrigin;
use crate::platforms::feishu::operator_dm;
use crate::platforms::feishu::package::NAME;
use crate::platforms::feishu::read_view::{bot_name, message_view};
use crate::platforms::feishu::thread_contract::FEISHU;

const TOPIC_PAGE_TOKEN_PREFIX: &str = "charliebot-topic-v1:";

/// Feishu advances past every listed item. The cursor keeps an overflow reply with its topic so paging cannot skip it.
#[derive(Deserialize, Serialize)]
struct TopicPageCursor {
  thread_id: String,
  page_token: Option<String>,
  buffered_message_id: Option<String>,
}

impl Bot {
  /// The session's pending summons' composite mention ids. A mention is a string id. Any other value fails the read.
  async fn pending_summon_ids(
    &self,
    session_id: &str,
  ) -> Result<HashSet<String>, ThreadReplyError> {
    let events = thread_entry::load_chat_events(&self.handles.features, session_id).await?;
    thread_entry::pending_summon_mention_ids(
      &FEISHU,
      &self.handles.features.store,
      session_id,
      &events,
      |mention| {
        mention.as_str().context("a summon's mention id is not a string").map(str::to_string)
      },
    )
    .map_err(ThreadReplyError::failure)
  }

  /// The read of the session's topic, which acks the unread messages the window returns. The window follows the
  /// shared thread-read rule: a pending summon's message opens it only when that message and the oldest unread message
  /// fit inside one `limit`-sized window. The summon's root message rides first, outside the count, when the thread's
  /// listing does not carry it.
  pub async fn read_thread(
    &self,
    session_id: &str,
    thread: Option<&str>,
    limit: usize,
  ) -> Result<Value, ThreadReplyError> {
    let session =
      thread_entry::thread_read_session(&FEISHU, &self.handles.features, session_id, thread)
        .await?;
    let origin: FeishuOrigin =
      serde_json::from_value(session.origin.clone()).map_err(ThreadReplyError::failure)?;
    let read_point = arrival::read_point(&self.handles.features, &FEISHU, &session.origin)?;
    let config = self.config().map_err(ThreadReplyError::failure)?;
    let allowed = &config.section::<FeishuConfig>(NAME).allowed_users;
    let client = self.client().map_err(ThreadReplyError::failure)?;
    let chat_id = operator_dm::api_chat_id(&origin.chat_id);
    let directory = self.read_directory(&client, chat_id, allowed).await?;
    let adapter = Arc::new(FeishuThreadAdapter::new(self.clone()));
    let thread_messages = adapter.conversation(&session.origin).await.map_err(api_failure)?;
    for message in &thread_messages {
      require_thread_message_group(message, chat_id)?;
    }
    let root = adapter.root_message(&origin, &thread_messages).await.map_err(api_failure)?;
    if let Some(root) = &root {
      require_thread_message_group(root, chat_id)?;
    }
    let pending = self.pending_summon_ids(session_id).await?;
    let dyn_adapter: Arc<dyn ThreadAdapter> = adapter.clone();
    let unread_ids = reply_list::read_unread_ids(
      &dyn_adapter,
      &self.handles,
      &session.meta,
      &session.origin,
      &thread_messages,
    )
    .await?;
    let thread = (FEISHU.listener.thread_of)(&session.origin)
      .ok_or_else(|| ThreadReplyError::failure("the Feishu origin carries no thread id"))?;
    let window = thread_read::read_window(
      &adapter,
      &self.handles,
      session_id,
      &thread,
      ThreadRead {
        messages: &thread_messages,
        unread_ids: &unread_ids,
        pending: &pending,
        read_point: read_point.as_deref(),
        limit,
      },
      |message| message.id.as_str(),
    )
    .await?;
    let mut messages = Vec::new();
    if let Some(root) = root {
      messages.push(message_view(&root, false, pending.contains(&root.id), &directory));
    }
    messages.extend(thread_messages[window.first..window.last].iter().map(|message| {
      message_view(
        message,
        unread_ids.contains(&message.id),
        pending.contains(&message.id),
        &directory,
      )
    }));
    Ok(json!({
      (thread_read::MESSAGES): messages,
      (FEISHU.read_point_key()): window.read_point,
      (thread_read::MORE_UNREAD): window.more_unread,
      (BOT): directory.bot_json(),
      (BOT_NAME): bot_name(&directory),
      (MEMBERS): directory.members_json(),
    }))
  }

  /// The read of up to `limit` messages from the session group's main chat, newest first, without changing the topic
  /// read point.
  pub async fn read_chat(
    &self,
    session_id: &str,
    thread: Option<&str>,
    limit: usize,
    page: Option<&str>,
  ) -> Result<Value, ThreadReplyError> {
    let session =
      thread_entry::thread_read_session(&FEISHU, &self.handles.features, session_id, thread)
        .await?;
    let origin: FeishuOrigin =
      serde_json::from_value(session.origin.clone()).map_err(ThreadReplyError::failure)?;
    let chat_id = operator_dm::api_chat_id(&origin.chat_id);
    let config = self.config().map_err(ThreadReplyError::failure)?;
    let allowed = &config.section::<FeishuConfig>(NAME).allowed_users;
    let client = self.client().map_err(ThreadReplyError::failure)?;
    let directory = self.read_directory(&client, chat_id, allowed).await?;
    let mut messages = Vec::with_capacity(limit);
    let mut page_token = page.map(str::to_string);
    let next_page = loop {
      let page_size = (limit - messages.len()).min(PAGE_SIZE);
      let page = client
        .chat_messages(chat_id, page_size, page_token.as_deref())
        .await
        .map_err(api_failure)?;
      for item in &page.items {
        require_item_group(item, chat_id)?;
      }
      messages.extend(
        page
          .items
          .iter()
          .map(|item| thread_message(item).map_err(ThreadReplyError::failure))
          .collect::<Result<Vec<_>, _>>()?,
      );
      if messages.len() >= limit || page.next_page_token.is_none() {
        break page.next_page_token;
      }
      page_token = page.next_page_token;
    };
    let pending = self.pending_summon_ids(session_id).await?;
    let mut output = json!({
      (thread_read::MESSAGES): messages
        .iter()
        .map(|message| message_view(message, false, pending.contains(&message.id), &directory))
        .collect::<Vec<_>>(),
      (BOT): directory.bot_json(),
      (BOT_NAME): bot_name(&directory),
      (MEMBERS): directory.members_json(),
    });
    if let Some(token) = next_page {
      output["next_page"] = json!(token);
    }
    Ok(output)
  }

  /// The read of up to `limit` messages in one topic of the session's group, oldest first, without changing its
  /// read point.
  pub async fn read_topic(
    &self,
    session_id: &str,
    thread: Option<&str>,
    thread_id: &str,
    limit: usize,
    page: Option<&str>,
  ) -> Result<Value, ThreadReplyError> {
    let session =
      thread_entry::thread_read_session(&FEISHU, &self.handles.features, session_id, thread)
        .await?;
    let origin: FeishuOrigin =
      serde_json::from_value(session.origin.clone()).map_err(ThreadReplyError::failure)?;
    let chat_id = operator_dm::api_chat_id(&origin.chat_id);
    let config = self.config().map_err(ThreadReplyError::failure)?;
    let allowed = &config.section::<FeishuConfig>(NAME).allowed_users;
    let client = self.client().map_err(ThreadReplyError::failure)?;
    let directory = self.read_directory(&client, chat_id, allowed).await?;
    let cursor = page
      .map(|token| decode_topic_page_cursor(token, thread_id))
      .transpose()?
      .unwrap_or(TopicPageCursor {
        thread_id: thread_id.to_string(),
        page_token: None,
        buffered_message_id: None,
      });
    let mut page_token = cursor.page_token;
    let mut buffered_message_id = None;
    let mut messages = Vec::with_capacity(limit);
    if let Some(message_id) = cursor.buffered_message_id {
      let item = client.message(&message_id).await.map_err(api_failure)?;
      require_item_group(&item, chat_id)?;
      messages.push(thread_message(&item).map_err(ThreadReplyError::failure)?);
    }
    let mut first_page = page.is_none();
    while messages.len() < limit && (first_page || page_token.is_some()) {
      let page_size = (limit - messages.len()).min(PAGE_SIZE);
      let response = client
        .thread_messages_sized(thread_id, page_size, page_token.as_deref())
        .await
        .map_err(api_failure)?;
      for item in &response.items {
        require_item_group(item, chat_id)?;
      }
      if first_page {
        let root_id = response
          .items
          .iter()
          .find_map(|item| item.get(ROOT_ID).filter(|value| !value.is_null()))
          .map(|value| {
            value
              .as_str()
              .context("a Feishu topic message has a non-string root_id")
              .map_err(ThreadReplyError::failure)
          })
          .transpose()?;
        if let Some(root_id) = root_id
          && !response
            .items
            .iter()
            .any(|item| item.get(MESSAGE_ID).and_then(Value::as_str) == Some(root_id))
        {
          let root = client.message(root_id).await.map_err(api_failure)?;
          require_item_group(&root, chat_id)?;
          messages.push(thread_message(&root).map_err(ThreadReplyError::failure)?);
        }
        first_page = false;
      }
      messages.extend(
        response
          .items
          .iter()
          .map(|item| thread_message(item).map_err(ThreadReplyError::failure))
          .collect::<Result<Vec<_>, _>>()?,
      );
      page_token = response.next_page_token;
      if messages.len() > limit {
        let overflow = messages.pop().expect("a topic page over the limit has a last message");
        buffered_message_id =
          Some(message_id_of(&overflow.id).map_err(ThreadReplyError::failure)?.to_string());
      }
    }
    if messages.is_empty() {
      return Err(ThreadReplyError::refused(
        StatusCode::NOT_FOUND,
        "the topic has no message in this session's group",
      ));
    }
    let pending = self.pending_summon_ids(session_id).await?;
    let mut output = json!({
      (thread_read::MESSAGES): messages
        .iter()
        .map(|message| message_view(message, false, pending.contains(&message.id), &directory))
        .collect::<Vec<_>>(),
      (BOT): directory.bot_json(),
      (BOT_NAME): bot_name(&directory),
      (MEMBERS): directory.members_json(),
    });
    if let Some(token) = topic_next_page_token(thread_id, page_token, buffered_message_id)? {
      output["next_page"] = json!(token);
    }
    Ok(output)
  }
}

fn decode_topic_page_cursor(
  token: &str,
  thread_id: &str,
) -> Result<TopicPageCursor, ThreadReplyError> {
  let Some(encoded) = token.strip_prefix(TOPIC_PAGE_TOKEN_PREFIX) else {
    return Ok(TopicPageCursor {
      thread_id: thread_id.to_string(),
      page_token: Some(token.to_string()),
      buffered_message_id: None,
    });
  };
  if encoded.is_empty() || encoded.len() % 2 != 0 {
    return Err(invalid_topic_page_token());
  }
  let mut bytes = Vec::with_capacity(encoded.len() / 2);
  for pair in encoded.as_bytes().as_chunks::<2>().0 {
    let high = str_methods::hex_value(char::from(pair[0])).ok_or_else(invalid_topic_page_token)?;
    let low = str_methods::hex_value(char::from(pair[1])).ok_or_else(invalid_topic_page_token)?;
    bytes.push((high << 4) | low);
  }
  let cursor: TopicPageCursor =
    serde_json::from_slice(&bytes).map_err(|_| invalid_topic_page_token())?;
  if cursor.thread_id != thread_id
    || (cursor.page_token.is_none() && cursor.buffered_message_id.is_none())
  {
    return Err(invalid_topic_page_token());
  }
  Ok(cursor)
}

fn topic_next_page_token(
  thread_id: &str,
  page_token: Option<String>,
  buffered_message_id: Option<String>,
) -> Result<Option<String>, ThreadReplyError> {
  if buffered_message_id.is_none()
    && !page_token.as_deref().is_some_and(|token| token.starts_with(TOPIC_PAGE_TOKEN_PREFIX))
  {
    return Ok(page_token);
  }
  let cursor =
    TopicPageCursor { thread_id: thread_id.to_string(), page_token, buffered_message_id };
  let bytes = serde_json::to_vec(&cursor).map_err(ThreadReplyError::failure)?;
  let digits = b"0123456789abcdef";
  let mut token = String::with_capacity(TOPIC_PAGE_TOKEN_PREFIX.len() + bytes.len() * 2);
  token.push_str(TOPIC_PAGE_TOKEN_PREFIX);
  for byte in bytes {
    token.push(digits[(byte >> 4) as usize] as char);
    token.push(digits[(byte & 0x0f) as usize] as char);
  }
  Ok(Some(token))
}

fn invalid_topic_page_token() -> ThreadReplyError {
  ThreadReplyError::refused(StatusCode::UNPROCESSABLE_ENTITY, "the topic page token is invalid")
}

fn require_item_group(item: &Value, chat_id: &str) -> Result<(), ThreadReplyError> {
  require_chat_id(item.get(CHAT_ID).and_then(Value::as_str), chat_id)
}

fn require_thread_message_group(
  message: &ThreadMessage,
  chat_id: &str,
) -> Result<(), ThreadReplyError> {
  require_chat_id(
    message.metadata.as_ref().and_then(|metadata| metadata.get(CHAT_ID)).and_then(Value::as_str),
    chat_id,
  )
}

fn require_chat_id(item_chat_id: Option<&str>, chat_id: &str) -> Result<(), ThreadReplyError> {
  let item_chat_id =
    item_chat_id.context("a Feishu message has no chat_id").map_err(ThreadReplyError::failure)?;
  if item_chat_id == chat_id {
    Ok(())
  } else {
    Err(ThreadReplyError::refused(
      StatusCode::NOT_FOUND,
      "the message is not in this session's group",
    ))
  }
}

impl Bot {
  /// The readback of `charliebot feishu check`: each setup check with its outcome, and `ok` when all of them pass. The
  /// checks are: a tenant token, the bot's open_id, the long-connection endpoint, and a non-empty owner list
  /// (`allowed_users`). Refusals: 409 when the app id or secret is unset.
  pub async fn check_setup(&self) -> Result<Value, ThreadReplyError> {
    let credentials = self.handles.features.credentials.get().map_err(ThreadReplyError::failure)?;
    for key in ["app_id", "app_secret"] {
      if matches!(credentials.get(NAME, key), Ok(None)) {
        return Err(ThreadReplyError::refused(
          StatusCode::CONFLICT,
          format!("credentials.feishu.{key} is not set"),
        ));
      }
    }
    let client = self.client().map_err(ThreadReplyError::failure)?;
    let config = self.config().map_err(ThreadReplyError::failure)?;
    let allowed = &config.section::<FeishuConfig>(NAME).allowed_users;
    let token = check_token(&client).await;
    let bot_open_id = check_bot(&client).await;
    let endpoint = check_endpoint(&client).await;
    let allow_list = json!({"ok": !allowed.is_empty(), "count": allowed.len()});
    let ok =
      [&token, &bot_open_id, &endpoint, &allow_list].iter().all(|check| check["ok"] == json!(true));
    Ok(json!({
      "ok": ok,
      "tenant_token": token,
      "bot": bot_open_id,
      "long_connection_endpoint": endpoint,
      "allowed_users": allow_list,
    }))
  }

  /// The download of one image or file from the session's group into its session directory. Refusals: 404 unknown
  /// session or message from another group, 409 no Feishu thread, 422 invalid message id or output path, and 502 Feishu
  /// refusal.
  pub async fn download(
    &self,
    session_id: &str,
    thread: Option<&str>,
    message_id: &str,
    file_key: &str,
    kind: &str,
    output: &str,
  ) -> Result<Value, ThreadReplyError> {
    let session =
      thread_entry::require_thread_session(&FEISHU, &self.handles.features, session_id, thread)
        .await?;
    let origin: FeishuOrigin =
      serde_json::from_value(session.origin.clone()).map_err(ThreadReplyError::failure)?;
    let chat_id = operator_dm::api_chat_id(&origin.chat_id);
    let om_id = message_id_of(message_id).map_err(|error| {
      ThreadReplyError::refused(StatusCode::UNPROCESSABLE_ENTITY, error.to_string())
    })?;
    let session_dir = self.handles.features.store.session_dir(session_id);
    let target = output_inside(&session_dir, output).map_err(|error| {
      ThreadReplyError::refused(StatusCode::UNPROCESSABLE_ENTITY, error.to_string())
    })?;
    let client = self.client().map_err(ThreadReplyError::failure)?;
    let message = client.message(om_id).await.map_err(api_failure)?;
    require_item_group(&message, chat_id)?;
    let bytes = client.download_resource(om_id, file_key, kind).await.map_err(api_failure)?;
    std::fs::write(&target, &bytes).map_err(|error| {
      ThreadReplyError::failure(format!("could not write {}: {error}", target.display()))
    })?;
    Ok(json!({"path": paths::display(&target), "bytes": bytes.len()}))
  }
}

async fn check_token(client: &FeishuClient) -> Value {
  match client.tenant_token().await {
    Ok(_) => json!({"ok": true}),
    Err(error) => json!({"ok": false, "error": error.to_string()}),
  }
}

async fn check_bot(client: &FeishuClient) -> Value {
  match client.bot_info().await {
    Ok(info) => json!({"ok": true, "open_id": info.open_id, "app_name": info.app_name}),
    Err(error) => json!({"ok": false, "error": error.to_string()}),
  }
}

async fn check_endpoint(client: &FeishuClient) -> Value {
  match client.long_connection_endpoint().await {
    Ok(_) => json!({"ok": true}),
    Err(error) => json!({"ok": false, "error": error.to_string()}),
  }
}

/// The output path, checked to sit inside `session_dir`. The path must be absolute, its parent directory must already
/// exist inside the session directory, and it must not name an existing directory.
fn output_inside(session_dir: &Path, output: &str) -> anyhow::Result<PathBuf> {
  let path = Path::new(output);
  if !path.is_absolute() {
    bail!("the output path must be absolute: {output}");
  }
  if path.components().any(|part| matches!(part, Component::ParentDir)) {
    bail!("the output path must not contain '..': {output}");
  }
  let parent = path.parent().context("the output path has no directory")?;
  let parent = parent
    .canonicalize()
    .with_context(|| format!("the output directory {} does not exist", parent.display()))?;
  let session = session_dir
    .canonicalize()
    .with_context(|| format!("the session directory {} does not exist", session_dir.display()))?;
  if !paths::is_within(&parent, &session) {
    bail!("the output path {output} is outside the session directory");
  }
  Ok(parent.join(path.file_name().context("the output path names no file")?))
}

#[cfg(test)]
#[path = "commands_tests.rs"]
mod tests;
