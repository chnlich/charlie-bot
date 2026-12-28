//! The Slack implementation of the shared thread adapter: the Web API calls that read, post and react in a thread, and
//! the Slack address of a thread origin. A leaf of the Slack listener, so the listener and its intake both name it.

use charliebot_core::event_types::BOT_ID;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use crate::listener::policy::is_new_message_subtype;
use crate::summon::{self, SLACK_NAMESPACE};
use crate::thread_base::{
  DmSummon, LinkAudience, OperatorDm, ThreadAdapter, ThreadPlatform, ThreadReplyError,
};
use crate::thread_entry::ThreadMessage;
use anyhow::{Context, Result};
use axum::http::StatusCode;
use charliebot_core::config::CharlieBotConfig;
use charliebot_core::text_repr::is_truthy;
use charliebot_services::FeatureContext;
use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};

use crate::platforms::slack::colleague::speaks_to_operator;
use crate::platforms::slack::config::{NAME, SlackConfig};
use crate::platforms::slack::metadata::STORED_THREAD_TS;
use crate::platforms::slack::slack_client::{
  MemberCheck, SlackClient, TEXT, THREAD_TS, USER, bot_name,
};
use crate::platforms::slack::thread_contract::SLACK;

/// The reaction that marks a summon as acknowledged.
pub(crate) const ACCEPTANCE_REACTION: &str = "eyes";

/// The deterministic session id for a Slack thread.
pub fn summon_session_id(team_id: &str, channel_id: &str, thread_ts: &str) -> String {
  summon::summon_session_id(SLACK_NAMESPACE, &SLACK, &[team_id, channel_id, thread_ts])
}

/// The Slack implementation of the shared thread adapter.
pub(crate) struct SlackThreadAdapter {
  features: Arc<FeatureContext>,
  client: Mutex<Option<Arc<SlackClient>>>,
  // The operator's user id and direct-message channel, resolved once per adapter (`operator_dm`).
  operator_dm: Mutex<Option<(String, String)>>,
}

impl SlackThreadAdapter {
  pub(crate) fn lazy(features: Arc<FeatureContext>) -> Self {
    Self { features, client: Mutex::new(None), operator_dm: Mutex::new(None) }
  }

  pub(crate) fn with_client(features: Arc<FeatureContext>, client: Arc<SlackClient>) -> Self {
    Self { features, client: Mutex::new(Some(client)), operator_dm: Mutex::new(None) }
  }

  fn client(&self) -> Result<Arc<SlackClient>> {
    let mut client = self.client.lock().expect("the Slack adapter client slot is never poisoned");
    if client.is_none() {
      *client = Some(Arc::new(SlackClient::from_features(&self.features)?));
    }
    Ok(Arc::clone(client.as_ref().expect("the Slack adapter client is initialized")))
  }

  /// The operator's Slack user id and the id of the direct-message channel the bot shares with them, resolved once
  /// per adapter: `conversations.open` answers the existing channel, so the read creates nothing. The first
  /// `slack.allowed_user_ids` entry is the host owner. None when the config names no operator.
  async fn operator_dm(&self) -> Result<Option<(String, String)>, ThreadReplyError> {
    let config = self.features.config.get().map_err(ThreadReplyError::failure)?;
    let Some(operator) = config.section::<SlackConfig>(NAME).allowed_user_ids.first().cloned()
    else {
      return Ok(None);
    };
    {
      let slot = self.operator_dm.lock().expect("the Slack adapter DM slot is never poisoned");
      if let Some((cached, channel)) = slot.as_ref()
        && cached == &operator
      {
        return Ok(Some((operator, channel.clone())));
      }
    }
    let channel = self
      .client()
      .map_err(ThreadReplyError::failure)?
      .open_dm(&operator)
      .await
      .map_err(ThreadReplyError::failure)?;
    *self.operator_dm.lock().expect("the Slack adapter DM slot is never poisoned") =
      Some((operator.clone(), channel.clone()));
    Ok(Some((operator, channel)))
  }
}

impl ThreadAdapter for SlackThreadAdapter {
  fn platform(&self) -> &ThreadPlatform {
    &SLACK
  }

  fn post<'a>(
    &'a self,
    address: &'a Value,
    text: &'a str,
    post_key: &'a str,
    session_id: &'a str,
  ) -> BoxFuture<'a, Result<()>> {
    Box::pin(async move {
      self
        .client()?
        .post_message(
          object_text(address, "channel_id"),
          text,
          object_text(address, STORED_THREAD_TS),
          post_key,
          session_id,
        )
        .await?;
      Ok(())
    })
  }

  fn own_post_session(&self, message: &ThreadMessage) -> Result<Option<String>, ThreadReplyError> {
    let Some(metadata) = message.metadata.as_ref() else {
      return Ok(None);
    };
    if metadata.get("event_type").and_then(Value::as_str) != Some("charliebot_post") {
      return Ok(None);
    }
    Ok(metadata.pointer("/event_payload/session_id").and_then(Value::as_str).map(str::to_string))
  }

  fn is_bot_post<'a>(
    &'a self,
    message: &'a ThreadMessage,
  ) -> BoxFuture<'a, Result<bool, ThreadReplyError>> {
    Box::pin(async move {
      let client = self.client().map_err(ThreadReplyError::failure)?;
      let identity = client.bot_identity().await.map_err(ThreadReplyError::failure)?;
      Ok(is_bot_message(identity, message))
    })
  }

  fn sender_label<'a>(
    &'a self,
    message: &'a ThreadMessage,
  ) -> BoxFuture<'a, Result<String, ThreadReplyError>> {
    Box::pin(async move {
      if let Some(user) = message.user.as_deref() {
        let client = self.client().map_err(ThreadReplyError::failure)?;
        return Ok(client.get_user_name(user).await);
      }
      message
        .author_name
        .clone()
        .or_else(|| message.bot_id.clone())
        .ok_or_else(|| ThreadReplyError::failure("the Slack message names no sender"))
    })
  }

  fn find_own_post_by_key<'a>(
    &'a self,
    address: &'a Value,
    post_key: &'a str,
    _text: &'a str,
    _created_after: &'a str,
    messages: Option<&'a [ThreadMessage]>,
  ) -> BoxFuture<'a, Result<bool>> {
    Box::pin(async move {
      let client = self.client()?;
      let identity = client.bot_identity().await?;
      let thread = match messages {
        Some(messages) => messages.to_vec(),
        None => thread_messages_of(
          client
            .get_thread_replies(
              object_text(address, "channel_id"),
              object_text(address, STORED_THREAD_TS),
            )
            .await?,
        )?,
      };
      Ok(thread.iter().any(|message| is_own_keyed_post(identity, message, post_key)))
    })
  }

  fn retract_post<'a>(
    &'a self,
    address: &'a Value,
    post_key: &'a str,
  ) -> BoxFuture<'a, Result<()>> {
    Box::pin(async move {
      let client = self.client()?;
      let identity = client.bot_identity().await?;
      let channel = object_text(address, "channel_id");
      let thread = thread_messages_of(
        client.get_thread_replies(channel, object_text(address, STORED_THREAD_TS)).await?,
      )?;
      for message in thread.iter().filter(|message| is_own_keyed_post(identity, message, post_key))
      {
        client
          .delete_message(channel, &message.id)
          .await
          .with_context(|| format!("message {} could not be deleted", message.id))?;
      }
      Ok(())
    })
  }

  fn add_ack<'a>(&'a self, block: &'a Value) -> BoxFuture<'a, Result<()>> {
    Box::pin(async move {
      self
        .client()?
        .add_reaction(
          object_text(block, "channel_id"),
          ACCEPTANCE_REACTION,
          object_text(block, SLACK.mention_key),
        )
        .await?;
      Ok(())
    })
  }

  fn remove_ack<'a>(&'a self, block: &'a Value) -> BoxFuture<'a, Result<()>> {
    Box::pin(async move {
      self
        .client()?
        .remove_reaction(
          object_text(block, "channel_id"),
          ACCEPTANCE_REACTION,
          object_text(block, SLACK.mention_key),
        )
        .await?;
      Ok(())
    })
  }

  fn read_thread<'a>(
    &'a self,
    origin: &'a Value,
    _config: &'a CharlieBotConfig,
  ) -> BoxFuture<'a, Result<Vec<ThreadMessage>>> {
    Box::pin(async move {
      let messages = self
        .client()?
        .get_thread_replies(
          object_text(origin, "channel_id"),
          object_text(origin, STORED_THREAD_TS),
        )
        .await?;
      messages
        .iter()
        .filter(|message| is_new_message_subtype(message.get("subtype").and_then(Value::as_str)))
        .map(|message| -> Result<ThreadMessage> {
          let id = message
            .get("ts")
            .and_then(Value::as_str)
            .context("Slack thread message has no ts")?
            .to_string();
          let user = message.get(USER).and_then(Value::as_str).map(str::to_string);
          let text = message
            .get(TEXT)
            .filter(|value| is_truthy(value))
            .map(charliebot_core::text_repr::value_str)
            .unwrap_or_default();
          Ok(ThreadMessage {
            author_name: bot_name(message),
            id,
            user,
            text,
            created_at: None,
            metadata: message.get("metadata").cloned(),
            bot_id: message.get(BOT_ID).and_then(Value::as_str).map(str::to_string),
          })
        })
        .collect()
    })
  }

  fn operator_present<'a>(
    &'a self,
    address: &'a Value,
  ) -> BoxFuture<'a, Result<bool, ThreadReplyError>> {
    Box::pin(async move {
      let config = self.features.config.get().map_err(ThreadReplyError::failure)?;
      let operators = &config.section::<SlackConfig>(NAME).allowed_user_ids;
      let client = self.client().map_err(ThreadReplyError::failure)?;
      let channel = object_text(address, "channel_id");
      match client
        .channel_has_member_status(channel, operators)
        .await
        .map_err(ThreadReplyError::failure)?
      {
        MemberCheck::Member => Ok(true),
        MemberCheck::NotMember => Ok(false),
        // Without `mpim:read` the member list of a multi-person group is unreadable: the operator's own messages and
        // mentions in the thread stand in for it until the scope is granted.
        MemberCheck::MissingMpimScope => {
          let thread_ts = object_text(address, STORED_THREAD_TS);
          let messages = client
            .get_thread_replies(channel, thread_ts)
            .await
            .map_err(ThreadReplyError::failure)?;
          Ok(messages.iter().any(|message| speaks_to_operator(message, operators)))
        }
      }
    })
  }

  /// The operator's direct-message place: `conversations.open` resolves the channel (the existing one when the DM
  /// already exists), the text posts as its new top-level message with the session's post mark, and the origin names
  /// the thread that message starts.
  fn open_operator_dm<'a>(
    &'a self,
    text: &'a str,
    post_key: &'a str,
    session_id: &'a str,
  ) -> BoxFuture<'a, Result<Option<OperatorDm>, ThreadReplyError>> {
    Box::pin(async move {
      let Some((_, channel)) = self.operator_dm().await? else {
        return Err(ThreadReplyError::failure(
          "slack.allowed_user_ids names no operator to direct-message",
        ));
      };
      let client = self.client().map_err(ThreadReplyError::failure)?;
      // Looked up before the post, so a failed lookup leaves nothing in the direct message.
      let identity = client.bot_identity().await.map_err(ThreadReplyError::failure)?;
      let team_id = identity
        .get("team_id")
        .and_then(Value::as_str)
        .ok_or_else(|| ThreadReplyError::failure("the Slack bot identity names no team_id"))?;
      let payload = client
        .post_marked_top_level(&channel, text, post_key, session_id)
        .await
        .map_err(ThreadReplyError::failure)?;
      let root_id = payload
        .get("ts")
        .or_else(|| payload.pointer("/message/ts"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| {
          ThreadReplyError::failure(format!(
            "the Slack direct message posted in channel {channel}, but the post names no ts"
          ))
        })?;
      Ok(Some(OperatorDm {
        origin: json!({"team_id": team_id, "channel_id": channel, (STORED_THREAD_TS): root_id}),
        root_id,
      }))
    })
  }

  fn dm_summon<'a>(
    &'a self,
    origin: &'a Value,
    message_id: &'a str,
  ) -> BoxFuture<'a, Result<DmSummon, ThreadReplyError>> {
    Box::pin(async move {
      let channel = object_text(origin, "channel_id");
      let thread_ts = object_text(origin, STORED_THREAD_TS);
      Ok(DmSummon {
        session_id: summon_session_id(object_text(origin, "team_id"), channel, thread_ts),
        block: json!({
          "channel_id": channel,
          (STORED_THREAD_TS): thread_ts,
          (SLACK.mention_key): message_id,
        }),
      })
    })
  }

  /// Whether `address` names the operator's direct-message channel: a `D`-prefixed channel id is compared with the
  /// one `conversations.open` resolves for the operator, so no `im:read` scope is needed. Every other channel is not
  /// the operator DM without a call.
  fn is_operator_dm<'a>(
    &'a self,
    address: &'a Value,
  ) -> BoxFuture<'a, Result<bool, ThreadReplyError>> {
    Box::pin(async move {
      let channel = object_text(address, "channel_id");
      if !channel.starts_with('D') {
        return Ok(false);
      }
      Ok(self.operator_dm().await?.is_some_and(|(_, dm)| dm == channel))
    })
  }

  /// The conversation's members, read in full at posting time: the link posts only when each one is an operator or the
  /// bot's own user. A member list that cannot be read in full is `Unverified`, as is a member who is neither.
  fn link_audience<'a>(
    &'a self,
    address: &'a Value,
  ) -> BoxFuture<'a, Result<LinkAudience, ThreadReplyError>> {
    Box::pin(async move {
      let config = self.features.config.get().map_err(ThreadReplyError::failure)?;
      let operators = &config.section::<SlackConfig>(NAME).allowed_user_ids;
      let client = self.client().map_err(ThreadReplyError::failure)?;
      let identity = client.bot_identity().await.map_err(ThreadReplyError::failure)?;
      let bot = identity
        .get("user_id")
        .and_then(Value::as_str)
        .context("the bot identity names no user_id")
        .map_err(ThreadReplyError::failure)?;
      let channel = object_text(address, "channel_id");
      let members = match client.channel_members(channel).await {
        Ok(members) => members,
        Err(error) => {
          return Ok(LinkAudience::Unverified(format!(
            "the conversation's member list could not be read in full, so its other readers are unknown ({error:#})"
          )));
        }
      };
      match members.iter().find(|member| !operators.contains(member) && member.as_str() != bot) {
        Some(other) => {
          Ok(LinkAudience::Unverified(format!("the conversation has another member, {other}")))
        }
        None => Ok(LinkAudience::OperatorAndBot),
      }
    })
  }

  fn upload_pictures<'a>(
    &'a self,
    pictures: &'a [PathBuf],
  ) -> BoxFuture<'a, Result<Vec<String>, ThreadReplyError>> {
    Box::pin(async move {
      let client = self.client().map_err(ThreadReplyError::failure)?;
      let mut file_ids = Vec::with_capacity(pictures.len());
      for path in pictures {
        let file_id = client.upload_file(path).await.map_err(|error| {
          ThreadReplyError::refused(
            StatusCode::BAD_GATEWAY,
            format!(
              "picture {} did not upload to Slack, so nothing was posted: {error:#}",
              path.display()
            ),
          )
        })?;
        file_ids.push(file_id);
      }
      Ok(file_ids)
    })
  }

  fn share_pictures<'a>(
    &'a self,
    address: &'a Value,
    file_ids: &'a [String],
  ) -> BoxFuture<'a, Result<Vec<String>, ThreadReplyError>> {
    Box::pin(async move {
      let client = self.client().map_err(ThreadReplyError::failure)?;
      client
        .complete_upload(
          object_text(address, "channel_id"),
          object_text(address, STORED_THREAD_TS),
          file_ids,
        )
        .await
        .map_err(|error| {
          ThreadReplyError::refused(
            StatusCode::BAD_GATEWAY,
            format!("its pictures did not share into the thread: {error:#}"),
          )
        })
    })
  }

  fn address_of(&self, origin: &Value) -> Value {
    json!({
      "channel_id": object_text(origin, "channel_id"),
      (STORED_THREAD_TS): object_text(origin, STORED_THREAD_TS),
    })
  }

  fn log_fields(&self, address: &Value) -> Value {
    let mut fields = Map::new();
    fields
      .insert("channel".to_string(), Value::String(object_text(address, "channel_id").to_string()));
    fields.insert(
      THREAD_TS.to_string(),
      Value::String(object_text(address, STORED_THREAD_TS).to_string()),
    );
    Value::Object(fields)
  }
}

fn object_text<'a>(object: &'a Value, field: &str) -> &'a str {
  object
    .get(field)
    .and_then(Value::as_str)
    .unwrap_or_else(|| panic!("Slack thread data has no string {field}"))
}

/// The thread messages of a `conversations.replies` listing, in the order Slack returns them.
fn thread_messages_of(messages: Vec<Value>) -> Result<Vec<ThreadMessage>> {
  messages
    .into_iter()
    .map(|message| -> Result<ThreadMessage> {
      Ok(ThreadMessage {
        author_name: bot_name(&message),
        id: message
          .get("ts")
          .and_then(Value::as_str)
          .context("Slack thread message has no ts")?
          .to_string(),
        user: message.get(USER).and_then(Value::as_str).map(str::to_string),
        text: message.get(TEXT).and_then(Value::as_str).unwrap_or_default().to_string(),
        created_at: None,
        metadata: message.get("metadata").cloned(),
        bot_id: message.get(BOT_ID).and_then(Value::as_str).map(str::to_string),
      })
    })
    .collect()
}

/// Whether `message` is this bot's post under `post_key`: a message of the bot's identity that carries the session's
/// post mark with that key.
fn is_own_keyed_post(identity: &Value, message: &ThreadMessage, post_key: &str) -> bool {
  let metadata = message.metadata.as_ref();
  let payload = metadata.and_then(|metadata| metadata.get("event_payload"));
  is_bot_message(identity, message)
    && metadata.and_then(|metadata| metadata.get("event_type")).and_then(Value::as_str)
      == Some("charliebot_post")
    && payload.and_then(|payload| payload.get("key")).and_then(Value::as_str) == Some(post_key)
}

/// Whether `message` is the bot's own, by the bot's user id or bot id in `identity` (the `auth.test` answer).
fn is_bot_message(identity: &Value, message: &ThreadMessage) -> bool {
  identity
    .get("user_id")
    .and_then(Value::as_str)
    .is_some_and(|user_id| message.user.as_deref() == Some(user_id))
    || identity
      .get(BOT_ID)
      .and_then(Value::as_str)
      .is_some_and(|bot_id| message.bot_id.as_deref() == Some(bot_id))
}
