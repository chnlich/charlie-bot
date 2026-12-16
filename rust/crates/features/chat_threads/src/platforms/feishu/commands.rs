//! The Feishu server-side commands behind `charliebot feishu read`, `download` and `check`.
//!
//! A default read pages the session's topic and acks its unread messages. Group chat and topic reads are read-only and
//! use the session origin's chat id. Downloads accept any message in that group.

use std::collections::{BTreeMap, HashSet};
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
use crate::platforms::feishu::fields::{CHAT_ID, MESSAGE_ID, MESSAGE_TYPE, ROOT_ID, THREAD_ID};
use crate::platforms::feishu::metadata::FeishuOrigin;
use crate::platforms::feishu::package::NAME;
use crate::platforms::feishu::thread_contract::FEISHU;

const TOPIC_PAGE_TOKEN_PREFIX: &str = "charliebot-topic-v1:";

/// Feishu advances past every listed item. The cursor keeps an overflow reply with its topic so paging cannot skip it.
#[derive(Deserialize, Serialize)]
struct TopicPageCursor {
  thread_id: String,
  page_token: Option<String>,
  buffered_message_id: Option<String>,
}

/// The readback's view of one message: ids and topic, listed person's name when available, text, type, and read flags.
fn message_view(
  message: &ThreadMessage,
  unread: bool,
  summon: bool,
  allowed: &BTreeMap<String, String>,
) -> Value {
  let meta = message.metadata.as_ref();
  let field = |name: &str| meta.and_then(|meta| meta.get(name)).cloned().unwrap_or(Value::Null);
  let author_id = message.user.clone().or_else(|| message.bot_id.clone());
  json!({
    (thread_read::ID): message.id,
    (MESSAGE_ID): field(MESSAGE_ID),
    (MESSAGE_TYPE): field(MESSAGE_TYPE),
    (THREAD_ID): field(THREAD_ID),
    (thread_read::AUTHOR_ID): author_id,
    (thread_read::PERSON): message.user.as_deref().and_then(|user| allowed.get(user)),
    (thread_read::TIMESTAMP): message.created_at,
    (thread_read::CONTENT): message.text,
    (thread_read::UNREAD): unread,
    (thread_read::SUMMON): summon,
  })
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
    limit: usize,
  ) -> Result<Value, ThreadReplyError> {
    let session =
      thread_entry::thread_read_session(&FEISHU, &self.handles.features, session_id).await?;
    let origin: FeishuOrigin =
      serde_json::from_value(session.origin.clone()).map_err(ThreadReplyError::failure)?;
    let read_point = arrival::read_point(&self.handles.features, &FEISHU, &session.origin)?;
    let config = self.config().map_err(ThreadReplyError::failure)?;
    let allowed = &config.section::<FeishuConfig>(NAME).allowed_users;
    let adapter = Arc::new(FeishuThreadAdapter::new(self.clone()));
    let thread_messages = adapter
      .thread_messages(&origin.root_id, origin.thread_id.as_deref())
      .await
      .map_err(api_failure)?;
    for message in &thread_messages {
      require_thread_message_group(message, &origin.chat_id)?;
    }
    let root = adapter.root_message(&origin, &thread_messages).await.map_err(api_failure)?;
    if let Some(root) = &root {
      require_thread_message_group(root, &origin.chat_id)?;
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
      messages.push(message_view(&root, false, pending.contains(&root.id), allowed));
    }
    messages.extend(thread_messages[window.first..window.last].iter().map(|message| {
      message_view(
        message,
        unread_ids.contains(&message.id),
        pending.contains(&message.id),
        allowed,
      )
    }));
    Ok(json!({
      (thread_read::MESSAGES): messages,
      (FEISHU.read_point_key()): window.read_point,
      (thread_read::MORE_UNREAD): window.more_unread,
    }))
  }

  /// The read of up to `limit` messages from the session group's main chat, newest first, without changing the topic
  /// read point.
  pub async fn read_chat(
    &self,
    session_id: &str,
    limit: usize,
    page: Option<&str>,
  ) -> Result<Value, ThreadReplyError> {
    let session =
      thread_entry::thread_read_session(&FEISHU, &self.handles.features, session_id).await?;
    let origin: FeishuOrigin =
      serde_json::from_value(session.origin.clone()).map_err(ThreadReplyError::failure)?;
    let config = self.config().map_err(ThreadReplyError::failure)?;
    let allowed = &config.section::<FeishuConfig>(NAME).allowed_users;
    let client = self.client().map_err(ThreadReplyError::failure)?;
    let mut messages = Vec::with_capacity(limit);
    let mut page_token = page.map(str::to_string);
    let next_page = loop {
      let page_size = (limit - messages.len()).min(PAGE_SIZE);
      let page = client
        .chat_messages(&origin.chat_id, page_size, page_token.as_deref())
        .await
        .map_err(api_failure)?;
      for item in &page.items {
        require_item_group(item, &origin.chat_id)?;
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
        .map(|message| message_view(message, false, pending.contains(&message.id), allowed))
        .collect::<Vec<_>>(),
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
    thread_id: &str,
    limit: usize,
    page: Option<&str>,
  ) -> Result<Value, ThreadReplyError> {
    let session =
      thread_entry::thread_read_session(&FEISHU, &self.handles.features, session_id).await?;
    let origin: FeishuOrigin =
      serde_json::from_value(session.origin.clone()).map_err(ThreadReplyError::failure)?;
    let config = self.config().map_err(ThreadReplyError::failure)?;
    let allowed = &config.section::<FeishuConfig>(NAME).allowed_users;
    let client = self.client().map_err(ThreadReplyError::failure)?;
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
      require_item_group(&item, &origin.chat_id)?;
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
        require_item_group(item, &origin.chat_id)?;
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
          require_item_group(&root, &origin.chat_id)?;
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
        .map(|message| message_view(message, false, pending.contains(&message.id), allowed))
        .collect::<Vec<_>>(),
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
      if credentials.get(NAME, key).is_none() {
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
    message_id: &str,
    file_key: &str,
    kind: &str,
    output: &str,
  ) -> Result<Value, ThreadReplyError> {
    let session =
      thread_entry::require_thread_session(&FEISHU, &self.handles.features, session_id).await?;
    let origin: FeishuOrigin =
      serde_json::from_value(session.origin.clone()).map_err(ThreadReplyError::failure)?;
    let om_id = message_id_of(message_id).map_err(|error| {
      ThreadReplyError::refused(StatusCode::UNPROCESSABLE_ENTITY, error.to_string())
    })?;
    let session_dir = self.handles.features.store.session_dir(session_id);
    let target = output_inside(&session_dir, output).map_err(|error| {
      ThreadReplyError::refused(StatusCode::UNPROCESSABLE_ENTITY, error.to_string())
    })?;
    let client = self.client().map_err(ThreadReplyError::failure)?;
    let message = client.message(om_id).await.map_err(api_failure)?;
    require_item_group(&message, &origin.chat_id)?;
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
  match client.bot_open_id().await {
    Ok(open_id) => json!({"ok": true, "open_id": open_id}),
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
mod tests {
  use super::*;
  use crate::platforms::feishu::adapter::composite_id;
  use crate::platforms::feishu::test_support::{Answer, Home, Recorded, serve};
  use serde_json::json;
  use std::sync::Arc;

  const CHAT_ID: &str = "oc_group";
  const OTHER_CHAT_ID: &str = "oc_other_group";
  const TOPIC_ID: &str = "omt_other_topic";
  const SESSION_ID: &str = "00000000-0000-4000-8000-000000000001";
  const USER_ID: &str = "ou_0000000000000000000000000000000000000001";

  fn origin() -> Value {
    json!({"tenant_key": "tenant", "chat_id": CHAT_ID, "root_id": "om_summon", "thread_id": "omt_summon"})
  }

  fn message(
    id: &str,
    created_at: &str,
    chat_id: &str,
    thread_id: Option<&str>,
    root_id: Option<&str>,
    content: &str,
  ) -> Value {
    json!({
      "message_id": id,
      "chat_id": chat_id,
      "thread_id": thread_id,
      "root_id": root_id,
      "msg_type": "text",
      "create_time": created_at,
      "sender": {"sender_type": "user", "id": USER_ID},
      "body": {"content": json!({"text": content}).to_string()},
    })
  }

  fn list(items: Vec<Value>, more: bool, token: Option<&str>) -> Answer {
    Answer::json(json!({
      "code": 0,
      "data": {"items": items, "has_more": more, "page_token": token},
    }))
  }

  fn api_error(status: u16, code: i64, message: &str) -> Answer {
    Answer {
      status,
      content_type: "application/json",
      body: json!({"code": code, "msg": message}).to_string().into_bytes(),
    }
  }

  fn response_items(items: Vec<Value>) -> Answer {
    Answer::json(json!({"code": 0, "data": {"items": items}}))
  }

  #[test]
  fn an_output_path_must_sit_inside_the_session_directory() {
    let dir = tempfile::tempdir().unwrap();
    let session = dir.path().join("session");
    std::fs::create_dir(&session).unwrap();
    let inside = output_inside(&session, &session.join("image.png").display().to_string()).unwrap();
    assert_eq!(inside.file_name().unwrap(), "image.png");
    let outside = dir.path().join("elsewhere.png");
    assert!(output_inside(&session, &outside.display().to_string()).is_err());
    assert!(output_inside(&session, "relative.png").is_err());
    assert!(
      output_inside(&session, &session.join("..").join("x.png").display().to_string()).is_err()
    );
  }

  #[test]
  fn a_composite_id_names_its_message_for_the_download_check() {
    assert_eq!(message_id_of(&composite_id("1700000000000", "om_1")).unwrap(), "om_1");
  }

  #[tokio::test]
  async fn group_chat_reads_are_newest_first_paged_and_leave_the_topic_read_point_untouched() {
    let home = Home::new();
    let read_point = "1700000000000-om_seen";
    let session_id = home.thread_session(SESSION_ID, origin(), Some(read_point)).await;
    let first = vec![
      message("om_new", "1700000002000", CHAT_ID, Some("omt_new_topic"), None, "newest"),
      message("om_middle", "1700000001000", CHAT_ID, None, None, "middle"),
    ];
    let older = vec![message("om_old", "1700000000000", CHAT_ID, None, None, "older")];
    let first_page = first.clone();
    let older_page = older.clone();
    let stub = serve(move |request| {
      if request.target.contains("page_token=older") {
        list(older_page.clone(), false, None)
      } else {
        list(first_page.clone(), true, Some("older"))
      }
    })
    .await;
    let bot = Bot::new(Arc::clone(&home.handles), stub.base_url.clone());
    let before = Some(json!(home.read_point(&session_id).await));

    let first_read = bot.read_chat(&session_id, 2, None).await.unwrap();
    assert_eq!(first_read["messages"].as_array().unwrap().len(), 2);
    assert_eq!(first_read["messages"][0]["content"], "newest");
    assert_eq!(first_read["messages"][0]["author_id"], USER_ID);
    assert_eq!(
      first_read["messages"][0]["timestamp"],
      crate::platforms::feishu::adapter::rfc3339_of_millis("1700000002000").unwrap()
    );
    assert_eq!(first_read["messages"][0]["thread_id"], "omt_new_topic");
    assert_eq!(first_read["messages"][1]["thread_id"], Value::Null);
    assert_eq!(first_read["next_page"], "older");

    let second_read = bot.read_chat(&session_id, 2, Some("older")).await.unwrap();
    assert_eq!(second_read["messages"][0]["content"], "older");
    assert!(second_read.get("next_page").is_none());
    assert_eq!(Some(json!(home.read_point(&session_id).await)), before);

    let requests = stub.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].target.contains("container_id_type=chat"));
    assert!(requests[0].target.contains("sort_type=ByCreateTimeDesc"));
    assert!(requests[0].target.contains("page_size=2"));
    assert!(requests[1].target.contains("page_token=older"));
    assert!(requests.iter().all(|request| !request.target.contains("/reactions")));
  }

  #[tokio::test]
  async fn group_chat_reads_fetch_a_second_api_page_to_fill_a_larger_limit() {
    let home = Home::new();
    let session_id = home.thread_session(SESSION_ID, origin(), Some("1700000000000-om_seen")).await;
    let first_page = (0..50)
      .map(|index| {
        message(&format!("om_first_{index}"), "1700000002000", CHAT_ID, None, None, "first page")
      })
      .collect::<Vec<_>>();
    let second_page = (0..10)
      .map(|index| {
        message(&format!("om_second_{index}"), "1700000001000", CHAT_ID, None, None, "second page")
      })
      .collect::<Vec<_>>();
    let first = first_page.clone();
    let second = second_page.clone();
    let stub = serve(move |request| {
      if request.target.contains("page_token=page_two") {
        list(second.clone(), true, Some("page_three"))
      } else {
        list(first.clone(), true, Some("page_two"))
      }
    })
    .await;
    let bot = Bot::new(Arc::clone(&home.handles), stub.base_url.clone());

    let readback = bot.read_chat(&session_id, 60, None).await.unwrap();
    assert_eq!(readback["messages"].as_array().unwrap().len(), 60);
    assert_eq!(readback["next_page"], "page_three");
    let requests = stub.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].target.contains("page_size=50"));
    assert!(requests[1].target.contains("page_size=10"));
    assert!(requests[1].target.contains("page_token=page_two"));
  }

  #[tokio::test]
  async fn topic_reads_pages_without_changing_the_read_point() {
    let home = Home::new();
    let read_point = "1700000000000-om_seen";
    let session_id = home.thread_session(SESSION_ID, origin(), Some(read_point)).await;
    let reply_one = message(
      "om_reply_one",
      "1700000000000",
      CHAT_ID,
      Some(TOPIC_ID),
      Some("om_topic_root"),
      "reply one",
    );
    let reply_two = message(
      "om_reply_two",
      "1700000001000",
      CHAT_ID,
      Some(TOPIC_ID),
      Some("om_topic_root"),
      "reply two",
    );
    let reply_three = message(
      "om_reply_three",
      "1700000002000",
      CHAT_ID,
      Some(TOPIC_ID),
      Some("om_topic_root"),
      "reply three",
    );
    let first = vec![reply_one.clone(), reply_two.clone()];
    let second = reply_two.clone();
    let third = reply_three.clone();
    let stub = serve(move |request: &Recorded| {
      if request.target.starts_with("/open-apis/im/v1/messages/om_topic_root") {
        response_items(vec![message(
          "om_topic_root",
          "1699999999000",
          CHAT_ID,
          Some(TOPIC_ID),
          None,
          "topic root",
        )])
      } else if request.target.starts_with("/open-apis/im/v1/messages/om_reply_two") {
        response_items(vec![second.clone()])
      } else if request.target.contains("page_token=topic_two") {
        list(vec![third.clone()], false, None)
      } else {
        list(first.clone(), true, Some("topic_two"))
      }
    })
    .await;
    let bot = Bot::new(Arc::clone(&home.handles), stub.base_url.clone());

    let readback = bot.read_topic(&session_id, TOPIC_ID, 2, None).await.unwrap();
    assert_eq!(
      readback["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|message| message["content"].as_str().unwrap())
        .collect::<Vec<_>>(),
      vec!["topic root", "reply one"]
    );
    assert!(readback["messages"].as_array().unwrap().len() <= 2);
    assert_eq!(readback["messages"][0]["thread_id"], TOPIC_ID);
    let next_page = readback["next_page"].as_str().unwrap();
    assert!(next_page.starts_with(TOPIC_PAGE_TOKEN_PREFIX));
    let wrong_topic =
      bot.read_topic(&session_id, "omt_wrong_topic", 2, Some(next_page)).await.unwrap_err();
    assert_eq!(wrong_topic.status, StatusCode::UNPROCESSABLE_ENTITY);

    let second_read = bot.read_topic(&session_id, TOPIC_ID, 2, Some(next_page)).await.unwrap();
    assert_eq!(
      second_read["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|message| message["content"].as_str().unwrap())
        .collect::<Vec<_>>(),
      vec!["reply two", "reply three"]
    );
    assert!(second_read.get("next_page").is_none());
    {
      let requests = stub.requests.lock().unwrap();
      assert!(requests.iter().any(|request| {
        request.target.contains("container_id_type=thread")
          && request.target.contains("sort_type=ByCreateTimeAsc")
      }));
      assert!(requests.iter().any(|request| request.target.contains("page_size=2")));
      assert!(requests.iter().any(|request| request.target.contains("page_token=topic_two")));
    }

    assert_eq!(Some(json!(home.read_point(&session_id).await)), Some(json!(read_point)));
  }

  #[tokio::test]
  async fn topic_reads_reject_other_groups_and_feishu_errors() {
    let home = Home::new();
    let read_point = "1700000000000-om_seen";
    let session_id = home.thread_session(SESSION_ID, origin(), Some(read_point)).await;
    let other = message(
      "om_cross",
      "1700000000000",
      OTHER_CHAT_ID,
      Some("omt_cross"),
      Some("om_cross_root"),
      "private",
    );
    let stub = serve(move |request: &Recorded| {
      if request.target.contains("container_id=omt_cross") {
        list(vec![other.clone()], false, None)
      } else {
        api_error(400, 230027, "permission denied")
      }
    })
    .await;
    let bot = Bot::new(Arc::clone(&home.handles), stub.base_url.clone());

    let cross_error = bot.read_topic(&session_id, "omt_cross", 10, None).await.unwrap_err();
    assert_eq!(cross_error.status, StatusCode::NOT_FOUND);
    assert_eq!(error_text(&cross_error), "the message is not in this session's group");
    let feishu_error = bot.read_topic(&session_id, "omt_refused", 10, None).await.unwrap_err();
    assert_eq!(feishu_error.status, StatusCode::BAD_GATEWAY);
    assert!(error_text(&feishu_error).contains("permission denied"));
    assert_eq!(Some(json!(home.read_point(&session_id).await)), Some(json!(read_point)));
  }

  #[tokio::test]
  async fn chat_and_default_topic_reads_refuse_messages_from_another_group() {
    let home = Home::new();
    let session_id = home.thread_session(SESSION_ID, origin(), Some("1700000000000-om_seen")).await;
    let foreign =
      message("om_foreign", "1700000001000", OTHER_CHAT_ID, Some("omt_foreign"), None, "private");
    let foreign_list = foreign.clone();
    let stub = serve(move |request| {
      if request.target.contains("container_id_type=chat") {
        list(vec![foreign_list.clone()], false, None)
      } else {
        list(vec![foreign.clone()], false, None)
      }
    })
    .await;
    let bot = Bot::new(Arc::clone(&home.handles), stub.base_url.clone());

    assert_eq!(
      bot.read_chat(&session_id, 10, None).await.unwrap_err().status,
      StatusCode::NOT_FOUND
    );
    assert_eq!(bot.read_thread(&session_id, 10).await.unwrap_err().status, StatusCode::NOT_FOUND);
  }

  #[tokio::test]
  async fn a_default_read_maps_feishu_refusals_to_bad_gateway() {
    let home = Home::new();
    let session_id = home.thread_session(SESSION_ID, origin(), Some("1700000000000-om_seen")).await;
    let stub = serve(move |_| api_error(400, 230027, "permission denied")).await;
    let bot = Bot::new(Arc::clone(&home.handles), stub.base_url.clone());

    let error = bot.read_thread(&session_id, 10).await.unwrap_err();
    assert_eq!(error.status, StatusCode::BAD_GATEWAY);
    assert!(error_text(&error).contains("permission denied"));
  }

  #[tokio::test]
  async fn a_default_read_checks_the_root_group_before_acknowledging_unread_replies() {
    let home = Home::new();
    let mut foreign_origin = origin();
    foreign_origin["root_id"] = json!("om_foreign_root");
    let session_id =
      home.thread_session(SESSION_ID, foreign_origin, Some("1699999999000-om_seen")).await;
    let reply = message(
      "om_reply",
      "1700000000000",
      CHAT_ID,
      Some("omt_summon"),
      Some("om_foreign_root"),
      "reply",
    );
    let foreign_root = message(
      "om_foreign_root",
      "1699999998000",
      OTHER_CHAT_ID,
      Some("omt_summon"),
      None,
      "foreign",
    );
    let root = foreign_root.clone();
    let stub = serve(move |request: &Recorded| {
      if request.target.starts_with("/open-apis/im/v1/messages/om_foreign_root") {
        response_items(vec![root.clone()])
      } else {
        list(vec![reply.clone()], false, None)
      }
    })
    .await;
    let bot = Bot::new(Arc::clone(&home.handles), stub.base_url.clone());
    let before = Some(json!(home.read_point(&session_id).await));

    let error = bot.read_thread(&session_id, 10).await.unwrap_err();
    assert_eq!(error.status, StatusCode::NOT_FOUND);
    assert_eq!(Some(json!(home.read_point(&session_id).await)), before);
  }

  #[tokio::test]
  async fn downloads_accept_any_message_in_the_group_and_reject_another_group() {
    let home = Home::new();
    let session_id = home.thread_session(SESSION_ID, origin(), None).await;
    let session_dir = home.features.store.session_dir(&session_id);
    std::fs::create_dir_all(&session_dir).unwrap();
    let image = b"synthetic-image".to_vec();
    let response_image = image.clone();
    let stub = serve(move |request| {
      if request.target == "/open-apis/im/v1/messages/om_main" {
        response_items(vec![message("om_main", "1700000000000", CHAT_ID, None, None, "image")])
      } else if request.target == "/open-apis/im/v1/messages/om_other" {
        response_items(vec![message(
          "om_other",
          "1700000000000",
          OTHER_CHAT_ID,
          None,
          None,
          "image",
        )])
      } else {
        Answer {
          status: 200,
          content_type: "application/octet-stream",
          body: response_image.clone(),
        }
      }
    })
    .await;
    let bot = Bot::new(Arc::clone(&home.handles), stub.base_url.clone());
    let output = session_dir.join("image.png");

    bot
      .download(
        &session_id,
        "1700000000000-om_main",
        "img_key",
        "image",
        &output.display().to_string(),
      )
      .await
      .unwrap();
    assert_eq!(std::fs::read(&output).unwrap(), image);
    let foreign = session_dir.join("foreign.png");
    assert_eq!(
      bot
        .download(
          &session_id,
          "1700000000000-om_other",
          "img_key",
          "image",
          &foreign.display().to_string()
        )
        .await
        .unwrap_err()
        .status,
      StatusCode::NOT_FOUND
    );
    assert!(!foreign.exists());
    assert_eq!(
      stub
        .requests
        .lock()
        .unwrap()
        .iter()
        .filter(|request| request.target.contains("/resources/"))
        .count(),
      1
    );
  }

  #[tokio::test]
  async fn default_read_keeps_its_existing_fields_and_adds_thread_id() {
    let home = Home::new();
    let read_point = "1700000000000-om_plain";
    let mut plain_origin = origin();
    plain_origin["root_id"] = json!("om_plain");
    let session_id = home.thread_session(SESSION_ID, plain_origin, Some(read_point)).await;
    let item =
      message("om_plain", "1700000000000", CHAT_ID, Some("omt_summon"), None, "existing output");
    let response = item.clone();
    let stub = serve(move |_| list(vec![response.clone()], false, None)).await;
    let bot = Bot::new(Arc::clone(&home.handles), stub.base_url.clone());

    let readback = bot.read_thread(&session_id, 50).await.unwrap();
    assert_eq!(
      readback,
      json!({
        "messages": [{
          "id": "1700000000000-om_plain",
          "message_id": "om_plain",
          "message_type": "text",
          "thread_id": "omt_summon",
          "author_id": USER_ID,
          "person": "tester",
          "timestamp": crate::platforms::feishu::adapter::rfc3339_of_millis("1700000000000").unwrap(),
          "content": "existing output",
          "unread": false,
          "summon": false,
        }],
        "read_point_id": read_point,
        "more_unread": 0,
      })
    );
  }

  #[tokio::test]
  async fn a_refused_reply_is_released_by_the_read_and_the_resend_posts() {
    let home = Home::new();
    let session_id = home.thread_session(SESSION_ID, origin(), Some("1699999999000-om_seen")).await;
    home.store_summon(&session_id, CHAT_ID, "om_summon", "1699999998000-om_summon").await;
    let unread = message(
      "om_reply",
      "1700000000000",
      CHAT_ID,
      Some("omt_summon"),
      Some("om_summon"),
      "unread follow up",
    );
    let stub = serve(move |request: &Recorded| {
      if request.method == "POST" && request.target.ends_with("/reply") {
        Answer::json(json!({"code": 0, "data": {"message_id": "om_posted"}}))
      } else if request.target.starts_with("/open-apis/im/v1/messages/om_summon") {
        response_items(vec![message(
          "om_summon",
          "1699999998000",
          CHAT_ID,
          Some("omt_summon"),
          None,
          "summon",
        )])
      } else if request.target.contains("/members") {
        Answer::json(
          json!({"code": 0, "data": {"items": [{"member_id": USER_ID}], "has_more": false}}),
        )
      } else {
        list(vec![unread.clone()], false, None)
      }
    })
    .await;
    let bot = Bot::new(Arc::clone(&home.handles), stub.base_url.clone());
    let posted = |stub: &crate::platforms::feishu::test_support::Stub| {
      stub
        .requests
        .lock()
        .expect("the request log is not poisoned")
        .iter()
        .any(|request| request.target.ends_with("/reply"))
    };

    let refused = bot
      .post_reply_with_caller_context(&session_id, "the answer", None, None, None)
      .await
      .unwrap_err();
    assert_eq!(refused.status, StatusCode::PRECONDITION_FAILED);
    assert!(!posted(&stub), "a refused reply posts nothing");

    let readback = bot.read_thread(&session_id, 10).await.unwrap();
    assert_eq!(readback["more_unread"], 0);

    bot.post_reply_with_caller_context(&session_id, "the answer", None, None, None).await.unwrap();
    assert!(posted(&stub), "the resend posts after the read");
  }

  /// A top-level summon's first reply passes the gate. Its topic has no thread until the reply creates one, so the thread
  /// listing is empty, and the answered message is the summon's root, which the gate reads from the root message.
  #[tokio::test]
  async fn a_top_level_summons_first_reply_passes_the_gate() {
    let home = Home::new();
    let top_level = json!({"tenant_key": "tenant", "chat_id": CHAT_ID, "root_id": "om_summon"});
    let session_id = home.thread_session(SESSION_ID, top_level, None).await;
    home.store_summon(&session_id, CHAT_ID, "om_summon", "1699999998000-om_summon").await;
    let posted = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let posted_in_stub = Arc::clone(&posted);
    let stub = serve(move |request: &Recorded| {
      if request.method == "POST" && request.target.ends_with("/reply") {
        posted_in_stub.store(true, std::sync::atomic::Ordering::SeqCst);
        Answer::json(json!({"code": 0, "data": {"message_id": "om_posted"}}))
      } else if request.target.starts_with("/open-apis/im/v1/messages/om_summon") {
        // The root names its thread once the first reply has created it.
        let mut root = message("om_summon", "1699999998000", CHAT_ID, None, None, "summon");
        if posted_in_stub.load(std::sync::atomic::Ordering::SeqCst) {
          root["thread_id"] = json!("omt_summon");
        }
        response_items(vec![root])
      } else if request.target.contains("/members") {
        Answer::json(
          json!({"code": 0, "data": {"items": [{"member_id": USER_ID}], "has_more": false}}),
        )
      } else {
        list(Vec::new(), false, None)
      }
    })
    .await;
    let bot = Bot::new(Arc::clone(&home.handles), stub.base_url.clone());

    bot
      .post_reply_with_caller_context(&session_id, "the answer", None, None, None)
      .await
      .expect("the first reply to a top-level summon passes the gate");

    assert!(posted.load(std::sync::atomic::Ordering::SeqCst), "the reply posts");
  }

  /// A summon the topic's read does not hold is refused by name (409), and nothing is posted.
  #[tokio::test]
  async fn an_answered_summon_missing_from_the_topic_read_is_refused_by_name() {
    let home = Home::new();
    let session_id = home.thread_session(SESSION_ID, origin(), None).await;
    home.store_summon(&session_id, CHAT_ID, "om_summon", "1700000000000-om_newer").await;
    let stub = serve(|request: &Recorded| {
      if request.method == "POST" && request.target.ends_with("/reply") {
        Answer::json(json!({"code": 0, "data": {"message_id": "om_posted"}}))
      } else if request.target.starts_with("/open-apis/im/v1/messages/om_summon") {
        response_items(vec![message(
          "om_summon",
          "1699999998000",
          CHAT_ID,
          Some("omt_summon"),
          None,
          "summon",
        )])
      } else if request.target.contains("/members") {
        Answer::json(
          json!({"code": 0, "data": {"items": [{"member_id": USER_ID}], "has_more": false}}),
        )
      } else {
        list(Vec::new(), false, None)
      }
    })
    .await;
    let bot = Bot::new(Arc::clone(&home.handles), stub.base_url.clone());

    let refused = bot
      .post_reply_with_caller_context(&session_id, "the answer", None, None, None)
      .await
      .unwrap_err();

    assert_eq!(refused.status, StatusCode::CONFLICT);
    let thread_entry::ThreadDetail::Structured(detail) = &refused.detail else {
      panic!("the refusal names its code: {refused}")
    };
    assert_eq!(detail["error"], "answered_message_missing");
    let posted = stub
      .requests
      .lock()
      .expect("the request log is not poisoned")
      .iter()
      .any(|r| r.target.ends_with("/reply"));
    assert!(!posted, "no reply reaches Feishu");
  }

  fn error_text(error: &ThreadReplyError) -> &str {
    match &error.detail {
      thread_entry::ThreadDetail::Text(text) => text,
      thread_entry::ThreadDetail::Structured(_) => panic!("expected a text error"),
    }
  }
}
