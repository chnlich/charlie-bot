//! `slack wait-answer`: reads one message's conversation with the user token until a person other than the operator
//! answers it. It serves the places where the bot hears nothing, such as the operator's direct messages.

use std::time::Duration;

use anyhow::{Context, Result};
use charliebot_cli_common::credentials::unavailable;
use charliebot_cli_common::exit::CliExit;
use charliebot_core::{home, slack_permalink};
use chrono::Utc;
use clap::Args;
use serde_json::Value;
use tokio::runtime::Builder;
use tokio::time::Instant;

use crate::listener::policy::is_new_message_subtype;
use crate::platforms::slack::auto_reply::message::{is_bot, is_direct};
use crate::platforms::slack::auto_reply::reader::SlackReader;
use crate::platforms::slack::auto_reply::ts::SlackTs;
use crate::platforms::slack::config;
use crate::platforms::slack::listener_platform::{ArchiveLink, parse_archive_link};
use crate::platforms::slack::slack_client::{API_BASE, SlackRefusal, USER};
use crate::platforms::slack::token::{TokenKind, cli_token};

/// How often the conversation is read, and how long before the wait gives up.
#[derive(Clone, Copy)]
pub(crate) struct Timing {
  pub(crate) poll: Duration,
  pub(crate) limit: Duration,
}

const TIMING: Timing =
  Timing { poll: Duration::from_secs(60), limit: Duration::from_secs(7 * 24 * 60 * 60) };

/// Slack's own account, whose notices name it as a user.
const SLACKBOT: &str = "USLACKBOT";

/// The `error` codes of an `ok: false` answer that a later read can get past.
const PASSING_ERRORS: [&str; 5] =
  ["ratelimited", "internal_error", "fatal_error", "service_unavailable", "request_timeout"];

/// The linked message: its channel, its time, and the root of its thread.
struct Asked {
  channel: String,
  sent: SlackTs,
  root: SlackTs,
}

/// Wait for a person's answer to one message, reading with the user token; a trigger runs it
///
/// `charliebot session trigger --cmd` runs it in the background and wakes the session when it ends. It reads about once
/// a minute and exits 0 at the first message after the linked one that a person other than the operator wrote: in the
/// linked message's thread and, in a direct message or group direct message, also at the top level. An answer from
/// before the start counts; bot and app posts and join notices do not. It prints the answer's link and time, no message
/// text. It exits 1 at an error that waiting cannot clear, and after seven days without an answer.
#[derive(Args)]
pub(super) struct WaitAnswerArgs {
  /// The message's link; a thread reply's link names its thread in `thread_ts`
  link: String,
}

/// Waits for the answer to the message that the link names, and prints the answer's link and time.
pub(super) fn command(args: &WaitAnswerArgs) -> Result<(), CliExit> {
  let home_dir = home::charliebot_home_dir()
    .map_err(|_| unavailable(config::NAME, TokenKind::User.key(), None))?;
  let user_token = cli_token(&home_dir, TokenKind::User)?;
  let runtime = Builder::new_current_thread()
    .enable_all()
    .build()
    .map_err(|error| CliExit::error(error.to_string()))?;
  let found = runtime.block_on(wait(API_BASE, user_token, &args.link, TIMING))?;
  println!("{found}");
  Ok(())
}

/// The line that names the answer, once there is one.
pub(crate) async fn wait(
  api_base: &str,
  user_token: String,
  link: &str,
  timing: Timing,
) -> Result<String, CliExit> {
  let asked = asked(link)?;
  let reader = SlackReader::new(api_base.to_string(), user_token)
    .map_err(|error| CliExit::error(format!("{error:#}")))?;
  let deadline = Instant::now() + timing.limit;
  loop {
    match read_answer(&reader, &asked).await {
      Ok(Some(found)) => return Ok(found),
      Ok(None) => {}
      Err(error) if passes(&error) => eprintln!("the read runs again: {error:#}"),
      Err(error) => return Err(CliExit::error(format!("{error:#}"))),
    }
    if Instant::now() >= deadline {
      return Err(CliExit::error(format!(
        "no answer in {} days; the wait has ended",
        timing.limit.as_secs() / 86_400
      )));
    }
    tokio::time::sleep(timing.poll).await;
  }
}

fn asked(link: &str) -> Result<Asked, CliExit> {
  let refused = || {
    CliExit::usage(format!("{link} is not the link of a Slack message, which ends in /p<digits>"))
  };
  let ArchiveLink { channel, message_ts, thread_ts } =
    parse_archive_link(link).ok_or_else(refused)?;
  let sent: SlackTs = message_ts.ok_or_else(refused)?.parse().map_err(|_| refused())?;
  let root = match thread_ts {
    Some(thread) => thread.parse().map_err(|_| refused())?,
    None => sent,
  };
  Ok(Asked { channel, sent, root })
}

/// The first answer the conversation holds now.
async fn read_answer(reader: &SlackReader, asked: &Asked) -> Result<Option<String>> {
  let operator = reader.operator().await?.user_id;
  let direct = is_direct(&reader.channel(&asked.channel).await?);
  let mut messages = reader.thread(&asked.channel, asked.root).await?;
  if direct {
    let latest = SlackTs::from_secs(Utc::now().timestamp() + 86_400);
    messages.extend(reader.history(&asked.channel, asked.sent, latest).await?);
  }
  let mut first: Option<(SlackTs, &Value)> = None;
  for message in &messages {
    let ts: SlackTs =
      message.get("ts").and_then(Value::as_str).context("a Slack message has no ts")?.parse()?;
    if ts > asked.sent && from_a_person(message, &operator) && first.is_none_or(|(at, _)| ts < at) {
      first = Some((ts, message));
    }
  }
  let Some((ts, message)) = first else { return Ok(None) };
  let mut link = slack_permalink::message_link(&asked.channel, &ts.to_string());
  if let Some(thread) = message.get("thread_ts").and_then(Value::as_str) {
    link = format!("{link}?thread_ts={thread}");
  }
  Ok(Some(format!("answer at {}: {link}", ts.rfc3339()?)))
}

fn from_a_person(message: &Value, operator: &str) -> bool {
  is_new_message_subtype(message.get("subtype").and_then(Value::as_str))
    && !is_bot(message, &[operator])
    && message
      .get(USER)
      .and_then(Value::as_str)
      .is_some_and(|user| user != operator && user != SLACKBOT)
}

/// Whether a later read can succeed where this one failed: Slack refusing the read for good, or a 4xx other than 429,
/// cannot; a lost connection, a rate limit, a 5xx and an unreadable body can.
fn passes(error: &anyhow::Error) -> bool {
  if let Some(refusal) = error.downcast_ref::<SlackRefusal>() {
    return PASSING_ERRORS.contains(&refusal.code.as_str());
  }
  let status = error.downcast_ref::<reqwest::Error>().and_then(reqwest::Error::status);
  !status.is_some_and(|status| status.is_client_error() && status.as_u16() != 429)
}
