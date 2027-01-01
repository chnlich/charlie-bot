//! The Slack listener's reads: the links a Slack channel or thread takes, and the reading of its place when a listener
//! attaches. A place's listener file key is `<team>-<channel>[-<thread_ts>]`; the team is the workspace the bot is in.

use anyhow::{Context, Result};
use charliebot_services::FeatureContext;
use charliebot_services::listener::ResolvedPlace;
use charliebot_store::layout::ARCHIVES_DIR_NAME;
use futures_util::future::BoxFuture;

use crate::platforms::slack::config::{NAME, SlackConfig};
use crate::platforms::slack::slack_client::SlackClient;

/// Resolves a Slack link into the place it names and reads that place from Slack. None when the link is not a Slack
/// archive link.
pub(crate) fn resolve_link<'a>(
  features: &'a FeatureContext,
  link: &'a str,
) -> BoxFuture<'a, Option<Result<ResolvedPlace>>> {
  Box::pin(async move {
    let (channel, thread_ts) = parse_link(link)?;
    Some(read_place(features, &channel, thread_ts.as_deref()).await)
  })
}

/// The operator's Slack users (`allowed_user_ids`).
pub(crate) fn operator_ids(features: &FeatureContext) -> Result<Vec<String>> {
  let config = features.config.get().context("load config")?;
  Ok(config.section::<SlackConfig>(NAME).allowed_user_ids.clone())
}

/// What a Slack message or channel link names: the channel, the message of the `p` segment, and the thread root of the
/// `thread_ts` query.
pub(crate) struct ArchiveLink {
  pub(crate) channel: String,
  pub(crate) message_ts: Option<String>,
  pub(crate) thread_ts: Option<String>,
}

/// The channel and, for a thread link, the thread's root timestamp. A reply's `thread_ts` query names the root; without
/// it the message itself is the root.
fn parse_link(link: &str) -> Option<(String, Option<String>)> {
  let link = parse_archive_link(link)?;
  Some((link.channel, link.thread_ts.or(link.message_ts)))
}

/// `https://<workspace>.slack.com/archives/<channel>[/p<digits>][?thread_ts=<ts>]`, or the same on `slack.com`, which is
/// the base of a link built without the workspace's name.
pub(crate) fn parse_archive_link(link: &str) -> Option<ArchiveLink> {
  let link = link.trim();
  let rest = link.strip_prefix("https://").or_else(|| link.strip_prefix("http://"))?;
  let (host, path) = rest.split_once('/')?;
  if host != "slack.com" && !host.ends_with(".slack.com") {
    return None;
  }
  let (path, query) = path.split_once('?').unwrap_or((path, ""));
  // The permalink's `archives` path segment, named by the store's constant (the name's one owner).
  let prefix = format!("{ARCHIVES_DIR_NAME}/");
  let mut segments = path.strip_prefix(prefix.as_str())?.split('/');
  let channel = segments
    .next()
    .filter(|channel| !channel.is_empty() && channel.chars().all(|c| c.is_ascii_alphanumeric()))?;
  let message = match segments.next() {
    None => None,
    Some(segment) => {
      let digits = segment.strip_prefix('p')?;
      if digits.len() != 16 || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
      }
      Some(format!("{}.{}", &digits[..10], &digits[10..]))
    }
  };
  let thread_ts =
    query.split('&').find_map(|pair| pair.strip_prefix("thread_ts=")).map(str::to_string);
  Some(ArchiveLink { channel: channel.to_string(), message_ts: message, thread_ts })
}

/// Read the place from Slack: the workspace id from `auth.test`, the conversation's name, and the newest message in the
/// thread
/// or the channel. A place the bot cannot read is an error.
async fn read_place(
  features: &FeatureContext,
  channel: &str,
  thread_ts: Option<&str>,
) -> Result<ResolvedPlace> {
  let client = SlackClient::from_features(features)?;
  let auth = client.auth_test().await?;
  let team =
    auth.get("team_id").and_then(|team| team.as_str()).context("auth.test names no team_id")?;
  let name = client.conversation_label(channel).await;
  match thread_ts {
    Some(thread_ts) => {
      let replies = client.get_thread_replies(channel, thread_ts).await?;
      let newest = replies
        .iter()
        .filter_map(|message| message.get("ts").and_then(|ts| ts.as_str()))
        .max()
        .map(str::to_string);
      if newest.is_none() {
        anyhow::bail!("the thread {thread_ts} in {channel} has no messages");
      }
      Ok(ResolvedPlace {
        key: format!("{team}-{channel}-{thread_ts}"),
        read_key: thread_ts.to_string(),
        label: format!("Slack {name} thread {thread_ts}"),
        newest,
      })
    }
    None => Ok(ResolvedPlace {
      key: format!("{team}-{channel}"),
      read_key: String::new(),
      label: format!("Slack {name}"),
      newest: client.get_channel_newest(channel).await?,
    }),
  }
}

#[cfg(test)]
mod tests {
  use super::{parse_link, resolve_link};
  use crate::platforms::slack::test_support::{FakeApi, Home};

  #[tokio::test]
  async fn a_place_is_labelled_by_the_person_or_the_channel_and_by_its_id_when_no_name_reads() {
    let fake = FakeApi::start(&[]).await;
    fake.set_user_display_name("U_PEER", "Dana Park");
    let label = async |fake: &FakeApi, channel: &str| {
      // The user token reads people's names; the bot token lacks `users:read`.
      let credentials = "slack:\n  bot_token: synthetic-bot\n  app_token: synthetic-app\n  user_token: synthetic-user\n";
      let home = Home::with_credentials(fake, credentials);
      let link = format!("https://ws.slack.com/archives/{channel}");
      resolve_link(&home.features, &link).await.unwrap().unwrap().label
    };
    assert_eq!(label(&fake, "D0SYNTHETIC").await, "Slack DM with Dana Park");
    assert_eq!(label(&fake, "C0SYNTHETIC").await, "Slack #synthetic-room");
    let nameless = FakeApi::start(&[]).await;
    assert_eq!(label(&nameless, "D0SYNTHETIC").await, "Slack #D0SYNTHETIC");
  }

  #[test]
  fn a_channel_link_names_the_channel_and_a_message_link_names_its_thread() {
    assert_eq!(
      parse_link("https://ws.slack.com/archives/C0SYNTHETIC"),
      Some(("C0SYNTHETIC".to_string(), None))
    );
    assert_eq!(
      parse_link("https://ws.slack.com/archives/C0SYNTHETIC/p1700000000000100"),
      Some(("C0SYNTHETIC".to_string(), Some("1700000000.000100".to_string())))
    );
    assert_eq!(
      parse_link(
        "https://ws.slack.com/archives/C0SYNTHETIC/p1700000900000200?thread_ts=1700000000.000100&cid=C0SYNTHETIC"
      ),
      Some(("C0SYNTHETIC".to_string(), Some("1700000000.000100".to_string())))
    );
  }

  #[test]
  fn a_link_that_is_not_a_slack_archive_names_no_place() {
    assert_eq!(parse_link("https://example.com/archives/C0SYNTHETIC"), None);
    assert_eq!(parse_link("https://ws.slack.com/messages/C0SYNTHETIC"), None);
    assert_eq!(parse_link("https://ws.slack.com/archives/C0SYNTHETIC/p17960317"), None);
  }
}
