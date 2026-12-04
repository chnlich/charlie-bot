//! The Slack listener hook: the links a Slack channel or thread takes, and the reading of its place when a listener
//! attaches. A place's listener file key is `<team>-<channel>[-<thread_ts>]`; the team is the workspace the bot is in.

use std::sync::Arc;

use anyhow::{Context, Result};
use charliebot_chat_threads::thread_entry::follow_wake_label;
use charliebot_registry::FeatureContext;
use charliebot_registry::listener::{ListenerPlace, ListenerPlatform, ResolvedPlace};
use charliebot_store::layout::ARCHIVES_DIR_NAME;
use futures_util::future::BoxFuture;

use crate::config::{NAME, SlackConfig};
use crate::slack_client::SlackClient;
use crate::thread_contract::{FOLLOW_TRIGGER_PREFIX, SLACK};

/// The Slack listener hook, registered under `slack`.
pub struct SlackListenerPlatform;

impl ListenerPlatform for SlackListenerPlatform {
  fn place(&self) -> &'static ListenerPlace {
    &SLACK.listener
  }

  fn origin_field(&self) -> &'static str {
    SLACK.origin_field
  }

  fn watermark_field(&self) -> &'static str {
    SLACK.watermark_field
  }

  fn resolve_link<'a>(
    &'a self,
    features: &'a FeatureContext,
    link: &'a str,
  ) -> BoxFuture<'a, Option<Result<ResolvedPlace>>> {
    Box::pin(async move {
      let (channel, thread_ts) = parse_link(link)?;
      Some(read_place(features, &channel, thread_ts.as_deref()).await)
    })
  }

  fn wake_prefix(&self) -> &'static str {
    FOLLOW_TRIGGER_PREFIX
  }

  fn wake_label(&self) -> String {
    follow_wake_label(&SLACK)
  }

  fn marks_own_posts(&self) -> bool {
    true
  }

  fn session_reopened<'a>(
    &'a self,
    features: &'a Arc<FeatureContext>,
    session_id: &'a str,
  ) -> BoxFuture<'a, Result<()>> {
    Box::pin(async move { crate::listener_intake::catch_up_session(features, session_id).await })
  }

  fn is_operator(&self, features: &FeatureContext, sender: &str) -> Result<bool> {
    let config = features.config.get().context("load config")?;
    Ok(config.section::<SlackConfig>(NAME).allowed_user_ids.iter().any(|id| id == sender))
  }
}

/// The channel and, for a thread link, the thread's root timestamp, of a Slack message or channel link:
/// `https://<workspace>.slack.com/archives/<channel>[/p<digits>][?thread_ts=<ts>]`. The `thread_ts` query names the root of a
/// reply's thread; the `p` segment names the message itself.
fn parse_link(link: &str) -> Option<(String, Option<String>)> {
  let link = link.trim();
  let rest = link.strip_prefix("https://").or_else(|| link.strip_prefix("http://"))?;
  let (host, path) = rest.split_once('/')?;
  if !host.ends_with(".slack.com") {
    return None;
  }
  let (path, query) = path.split_once('?').unwrap_or((path, ""));
  // The permalink's `archives` path segment, named by the store's constant (the name's one owner).
  let prefix = format!("{ARCHIVES_DIR_NAME}/");
  let mut segments = path.strip_prefix(prefix.as_str())?.split('/');
  let channel =
    segments.next().filter(|channel| !channel.is_empty() && channel.chars().all(|c| c.is_ascii_alphanumeric()))?;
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
  let thread_ts = query.split('&').find_map(|pair| pair.strip_prefix("thread_ts=")).map(str::to_string).or(message);
  Some((channel.to_string(), thread_ts))
}

/// Read the place from Slack: the workspace id from `auth.test`, the channel's name, and the newest message in the thread
/// or the channel. A place the bot cannot read is an error.
async fn read_place(features: &FeatureContext, channel: &str, thread_ts: Option<&str>) -> Result<ResolvedPlace> {
  let client = SlackClient::from_features(features)?;
  let auth = client.auth_test().await?;
  let team = auth.get("team_id").and_then(|team| team.as_str()).context("auth.test names no team_id")?;
  let name = client.get_channel_name(channel).await.unwrap_or_else(|| channel.to_string());
  match thread_ts {
    Some(thread_ts) => {
      let replies = client.get_thread_replies(channel, thread_ts).await?;
      let newest =
        replies.iter().filter_map(|message| message.get("ts").and_then(|ts| ts.as_str())).max().map(str::to_string);
      if newest.is_none() {
        anyhow::bail!("the thread {thread_ts} in {channel} has no messages");
      }
      Ok(ResolvedPlace {
        key: format!("{team}-{channel}-{thread_ts}"),
        read_key: thread_ts.to_string(),
        label: format!("Slack #{name} thread {thread_ts}"),
        newest,
      })
    }
    None => Ok(ResolvedPlace {
      key: format!("{team}-{channel}"),
      read_key: String::new(),
      label: format!("Slack #{name}"),
      newest: client.get_channel_newest(channel).await?,
    }),
  }
}

#[cfg(test)]
mod tests {
  use super::parse_link;

  #[test]
  fn a_channel_link_names_the_channel_and_a_message_link_names_its_thread() {
    assert_eq!(parse_link("https://ws.slack.com/archives/C0BAGK46DKK"), Some(("C0BAGK46DKK".to_string(), None)));
    assert_eq!(
      parse_link("https://ws.slack.com/archives/C0BAGK46DKK/p1796031704834899"),
      Some(("C0BAGK46DKK".to_string(), Some("1796031704.834899".to_string())))
    );
    assert_eq!(
      parse_link(
        "https://ws.slack.com/archives/C0BAGK46DKK/p1796032627215389?thread_ts=1796031704.834899&cid=C0BAGK46DKK"
      ),
      Some(("C0BAGK46DKK".to_string(), Some("1796031704.834899".to_string())))
    );
  }

  #[test]
  fn a_link_that_is_not_a_slack_archive_names_no_place() {
    assert_eq!(parse_link("https://example.com/archives/C0BAGK46DKK"), None);
    assert_eq!(parse_link("https://ws.slack.com/messages/C0BAGK46DKK"), None);
    assert_eq!(parse_link("https://ws.slack.com/archives/C0BAGK46DKK/p17960317"), None);
  }
}
