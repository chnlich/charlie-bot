//! The Discord listener's reads: the links a Discord channel or thread takes, and the reading of its place when a
//! listener attaches. A thread's listener file key is `<guild>-<parent channel>-<thread>`; a channel's is
//! `<guild>-<channel>`. A Discord place's messages are read by `listener_intake`, which the gateway and the reopen call.

use anyhow::{Context, Result};
use charliebot_services::FeatureContext;
use charliebot_services::listener::ResolvedPlace;
use futures_util::future::BoxFuture;

use crate::platforms::discord::api_base::api_base_of;
use crate::platforms::discord::config::{DiscordConfig, NAME};
use crate::platforms::discord::discord_client::{DiscordClient, is_thread_kind};
use crate::platforms::discord::discord_listener::client_of;

/// Resolves a Discord link into the channel it names and reads that place from Discord. None when the link is not a
/// Discord channel link.
pub(crate) fn resolve_link<'a>(
  features: &'a FeatureContext,
  link: &'a str,
) -> BoxFuture<'a, Option<Result<ResolvedPlace>>> {
  Box::pin(async move {
    let (guild, channel) = parse_link(link)?;
    Some(read_place(features, &guild, &channel).await)
  })
}

/// Whether `sender` is one of the operator's Discord users (`allowed_users`).
pub(crate) fn is_operator(features: &FeatureContext, sender: &str) -> Result<bool> {
  let config = features.config.get().context("load config")?;
  Ok(config.section::<DiscordConfig>(NAME).allowed_users.contains_key(sender))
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
async fn read_place(
  features: &FeatureContext,
  guild: &str,
  channel: &str,
) -> Result<ResolvedPlace> {
  let client = client_of(features, &api_base_of(features))?;
  let found =
    client.get_channel(channel).await.with_context(|| format!("read Discord channel {channel}"))?;
  let name = found.name.as_deref().unwrap_or(channel);
  let newest = newest_message(&client, channel).await?;
  if is_thread_kind(found.kind) {
    let parent =
      found.parent_id.as_deref().context("the Discord thread names no parent channel")?;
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
    assert_eq!(
      parse_link("https://discord.com/channels/111/222"),
      Some(("111".to_string(), "222".to_string()))
    );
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
