//! The line a session reads after its Slack draft went out: whether a session already waits for an answer there, and
//! the command that waits when none does. The bot hears an answer only in a channel it belongs to; everywhere else the
//! session waits with `slack wait-answer`, which reads with the user token.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use charliebot_store::{Store, listener_files};
use serde_json::Value;

use crate::listener::place::split_key;
use crate::platforms::slack::config::NAME;
use crate::platforms::slack::listener_platform::{ArchiveLink, parse_archive_link};
use crate::platforms::slack::slack_client::SlackClient;

/// The longest the line's lookup takes; the send waits on it.
const LOOKUP_LIMIT: Duration = Duration::from_secs(3);

/// Where the sent message stands: its channel, the root of its thread, and the link that names both.
struct Place {
  channel: String,
  root: String,
  link: String,
}

/// The line for the message that `session_id` sent to `target`, now at `url`. `None` when that session listens there
/// itself. A lookup that fails or overruns `LOOKUP_LIMIT` answers with the wait, which needs no lookup.
pub(crate) async fn line(
  bot: Result<Arc<SlackClient>>,
  home: &Path,
  store: &Store,
  session_id: &str,
  target: &Value,
  url: &str,
) -> Option<String> {
  line_within(bot, home, store, session_id, target, url, LOOKUP_LIMIT).await
}

pub(crate) async fn line_within(
  bot: Result<Arc<SlackClient>>,
  home: &Path,
  store: &Store,
  session_id: &str,
  target: &Value,
  url: &str,
  limit: Duration,
) -> Option<String> {
  let place = place(target, url)?;
  match tokio::time::timeout(limit, lookup(bot, home, store, session_id, target, &place)).await {
    Ok(Ok(line)) => line,
    Ok(Err(error)) => {
      tracing::warn!(session_id, error = %format!("{error:#}"), "draft_reply_line_lookup_failed");
      Some(wait_line(&place.link))
    }
    Err(_) => {
      tracing::warn!(session_id, "draft_reply_line_lookup_timed_out");
      Some(wait_line(&place.link))
    }
  }
}

/// The place of the sent message. A thread reply's permalink may lack `thread_ts`; the target holds it. `None` for a
/// link that is no message link or that a shell would not take inside the line's quotes.
fn place(target: &Value, url: &str) -> Option<Place> {
  if url.contains(['\'', '"', '$', '`', '\\']) {
    return None;
  }
  let ArchiveLink { channel, message_ts, thread_ts } = parse_archive_link(url)?;
  let sent_in = target.get("thread").and_then(Value::as_str);
  let mut link = url.to_string();
  if let (Some(thread), None) = (sent_in, &thread_ts) {
    let separator = if url.contains('?') { '&' } else { '?' };
    link = format!("{url}{separator}thread_ts={thread}");
  }
  let root = sent_in.map(str::to_string).or(thread_ts).or(message_ts)?;
  Some(Place { channel, root, link })
}

async fn lookup(
  bot: Result<Arc<SlackClient>>,
  home: &Path,
  store: &Store,
  session_id: &str,
  target: &Value,
  place: &Place,
) -> Result<Option<String>> {
  if let Some(holder) = listener(home, place)? {
    if holder == session_id {
      return Ok(None);
    }
    let meta = store.get_session(&holder).await?.context("the listener has no session")?;
    let name = meta.name.replace(['\n', '\r'], " ");
    return Ok(Some(format!(
      "Session \"{name}\" ({holder}) already listens there for the answer."
    )));
  }
  // A target of users is a direct message or a group direct message, which no session listens to by itself.
  if target.get("users").is_some() {
    return Ok(Some(wait_line(&place.link)));
  }
  let channel = bot?.channel_info(&place.channel).await?;
  let flag = |name: &str| channel.get(name).and_then(Value::as_bool) == Some(true);
  Ok(Some(if flag("is_member") && !flag("is_im") && !flag("is_mpim") {
    format!(
      "No session listens there for an answer. If you need the answer, run: charliebot slack listen '{}'",
      place.link
    )
  } else {
    wait_line(&place.link)
  }))
}

/// The session that listens to the message's thread, else the one that listens to its whole channel.
fn listener(home: &Path, place: &Place) -> Result<Option<String>> {
  let listeners = listener_files::list_listeners(home, NAME)?;
  let held = |thread: Option<&str>| {
    listeners.iter().find_map(|(key, file)| {
      let parts = split_key(key, 3).or_else(|| split_key(key, 2))?;
      (parts[1] == place.channel && parts.get(2).copied() == thread)
        .then(|| file.session_id.clone())
    })
  };
  Ok(held(Some(&place.root)).or_else(|| held(None)))
}

fn wait_line(link: &str) -> String {
  format!(
    "No session hears an answer there. If you need the answer, run: charliebot session trigger --max-wait 604800 \
     --message \"wait for a Slack answer\" --cmd \"charliebot slack wait-answer '{link}'\""
  )
}

#[cfg(test)]
mod tests;
