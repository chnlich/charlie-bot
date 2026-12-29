//! The user objects of the triggers' authors. The trigger search's hit for another app's bot carries no bot fields, so
//! only the author's user object says the post is a bot's before its conversation is read.

use std::collections::HashMap;

use anyhow::{Result, anyhow};
use serde_json::Value;
use tokio::sync::Mutex;

use super::reader::SlackReader;

/// One run's user objects by user id. The bot check remembers failures too, so later triggers skip that lookup.
#[derive(Default)]
pub(super) struct Authors(Mutex<HashMap<String, Result<Value, String>>>);

impl Authors {
  /// The user object of `user`.
  pub(super) async fn user_object(&self, slack: &SlackReader, user: &str) -> Result<Value> {
    let mut read = self.0.lock().await;
    if !read.contains_key(user) {
      let object = slack.user(user).await.map_err(|error| format!("{error:#}"));
      if let Err(error) = &object {
        tracing::warn!(event = "slack_auto_reply_author_unread", user, error = %error, "an author's user object could not be read");
      }
      read.insert(user.to_string(), object);
    }
    read[user].clone().map_err(|error| anyhow!("{error}"))
  }

  /// Audience and name checks need the profile even when the optional bot lookup failed.
  pub(super) async fn required(&self, slack: &SlackReader, user: &str) -> Result<Value> {
    let mut read = self.0.lock().await;
    if let Some(Ok(profile)) = read.get(user) {
      return Ok(profile.clone());
    }
    let profile = slack.user(user).await?;
    read.insert(user.to_string(), Ok(profile.clone()));
    Ok(profile)
  }

  /// Whether `user`'s object says it is a bot. An object that cannot be read, or holds no `is_bot`, does not say so: the
  /// caller goes on to read the conversation, and no person's message is left alone on a guess.
  pub(super) async fn is_bot(&self, slack: &SlackReader, user: &str) -> bool {
    let object = self.user_object(slack, user).await;
    object.is_ok_and(|object| object.get("is_bot").and_then(Value::as_bool) == Some(true))
  }
}
