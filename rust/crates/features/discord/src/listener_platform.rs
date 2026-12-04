//! The Discord listener hook: the links a Discord channel or thread takes, and the reading of its place when a listener
//! attaches. A thread's listener file key is `<guild>-<parent channel>-<thread>`; a channel's is `<guild>-<channel>`.
//! A Discord place's messages are read by `listener_intake`, which the gateway and the reopen call.

use std::sync::Arc;

use anyhow::{Context, Result};
use charliebot_chat_threads::thread_entry::follow_wake_label;
use charliebot_registry::FeatureContext;
use charliebot_registry::listener::{ListenerPlace, ListenerPlatform, ResolvedPlace};
use futures_util::future::BoxFuture;

use crate::api_base::api_base_of;
use crate::config::{DiscordConfig, NAME};
use crate::discord_client::{DiscordClient, is_thread_kind};
use crate::discord_listener::{client_of, listener_adapter};
use crate::thread_contract::{DISCORD, FOLLOW_TRIGGER_PREFIX};

/// The Discord listener hook, registered under `discord`.
pub struct DiscordListenerPlatform;

impl ListenerPlatform for DiscordListenerPlatform {
  fn place(&self) -> &'static ListenerPlace {
    &DISCORD.listener
  }

  fn origin_field(&self) -> &'static str {
    DISCORD.origin_field
  }

  fn watermark_field(&self) -> &'static str {
    DISCORD.watermark_field
  }

  fn resolve_link<'a>(
    &'a self,
    features: &'a FeatureContext,
    link: &'a str,
  ) -> BoxFuture<'a, Option<Result<ResolvedPlace>>> {
    Box::pin(async move {
      let (guild, channel) = parse_link(link)?;
      Some(read_place(features, &guild, &channel).await)
    })
  }

  fn wake_prefix(&self) -> &'static str {
    FOLLOW_TRIGGER_PREFIX
  }

  fn wake_label(&self) -> String {
    follow_wake_label(&DISCORD)
  }

  /// Catch the reopened session's listened Discord place up (`listener_intake::catch_up_session`).
  fn session_reopened<'a>(
    &'a self,
    features: &'a Arc<FeatureContext>,
    session_id: &'a str,
  ) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move {
      let client = client_of(features, &api_base_of(features))?;
      let adapter = listener_adapter(features, client.clone());
      crate::listener_intake::catch_up_session(&adapter, &client, features, session_id).await
    })
  }

  fn is_operator(&self, features: &FeatureContext, sender: &str) -> Result<bool> {
    let config = features.config.get().context("load config")?;
    Ok(config.section::<DiscordConfig>(NAME).allowed_users.contains_key(sender))
  }
}

/// The guild and channel of a Discord link: `https://discord.com/channels/<guild>/<channel>[/<message>]`. The message
/// segment names a message in the channel, and the place is the channel either way.
fn parse_link(link: &str) -> Option<(String, String)> {
  let link = link.trim();
  let rest = link.strip_prefix("https://").or_else(|| link.strip_prefix("http://"))?;
  let (host, path) = rest.split_once('/')?;
  if host != "discord.com" && !host.ends_with(".discord.com") {
    return None;
  }
  let path = path.split(['?', '#']).next()?;
  let mut segments = path.strip_prefix("channels/")?.split('/');
  let guild = snowflake(segments.next()?)?;
  let channel = snowflake(segments.next()?)?;
  if let Some(message) = segments.next() {
    snowflake(message)?;
  }
  if segments.next().is_some() {
    return None;
  }
  Some((guild, channel))
}

/// A Discord id: a non-empty run of digits.
fn snowflake(part: &str) -> Option<String> {
  (!part.is_empty() && part.chars().all(|c| c.is_ascii_digit())).then(|| part.to_string())
}

/// Read the place from Discord: the channel object, and the newest message in the channel or the thread. A thread's key
/// names its parent channel, which the channel object carries.
async fn read_place(features: &FeatureContext, guild: &str, channel: &str) -> Result<ResolvedPlace> {
  let client = client_of(features, &api_base_of(features))?;
  let found = client.get_channel(channel).await.with_context(|| format!("read Discord channel {channel}"))?;
  let name = found.name.as_deref().unwrap_or(channel);
  let newest = newest_message(&client, channel).await?;
  if is_thread_kind(found.kind) {
    let parent = found.parent_id.as_deref().context("the Discord thread names no parent channel")?;
    return Ok(ResolvedPlace {
      key: format!("{guild}-{parent}-{channel}"),
      read_key: channel.to_string(),
      label: format!("Discord thread {name}"),
      newest,
    });
  }
  Ok(ResolvedPlace {
    key: format!("{guild}-{channel}"),
    read_key: String::new(),
    label: format!("Discord #{name}"),
    newest,
  })
}

/// The id of the newest message in `channel`, or None when it has none.
async fn newest_message(client: &DiscordClient, channel: &str) -> Result<Option<String>> {
  Ok(client.get_messages(channel, None, 1).await?.last().map(|message| message.id.clone()))
}

#[cfg(test)]
mod tests {
  use super::parse_link;

  #[test]
  fn a_channel_or_message_link_names_its_channel() {
    assert_eq!(parse_link("https://discord.com/channels/111/222"), Some(("111".to_string(), "222".to_string())));
    assert_eq!(
      parse_link("https://discord.com/channels/111/333/444?foo=1"),
      Some(("111".to_string(), "333".to_string()))
    );
  }

  #[test]
  fn a_link_that_is_not_a_guild_channel_names_no_place() {
    assert_eq!(parse_link("https://example.com/channels/111/222"), None);
    assert_eq!(parse_link("https://discord.com/channels/@me/222"), None);
    assert_eq!(parse_link("https://discord.com/channels/111"), None);
    assert_eq!(parse_link("https://discord.com/channels/111/222/333/444"), None);
  }
}
