//! The `job_notices` scheduled handler: hands a training job's failure or idle alert in a Slack channel to the session
//! that submitted the job. A task file that names the handler turns it on, and its `handler_args` are the whole
//! configuration.
//!
//! Each fire reads the channel from the stored position. A post is finished when each of its jobs woke its session or
//! was reported in the post's thread, and only then the position moves past it. A repeat of a half-finished post adds
//! nothing: a wake has a fixed input id, and a reply that already sits in the thread is not sent again.

mod lookup;
mod post;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::ErrorKind;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use charliebot_core::fsutil;
use charliebot_services::{FeatureContext, HookError, Late, RuntimeHooks};
use charliebot_session_api::Handles;
use charliebot_store::StoreError;
use charliebot_store::metadata::SessionStatus;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use self::post::{Alert, Job, Kind};
use crate::platforms::slack::slack_client::SlackClient;

const HANDLER: &str = "job_notices";
/// A run that submitted a job was written at most this long before the job's alert is looked up. The longest gap seen
/// between a submit and its alert is under 9 hours.
const LOOKBACK: Duration = Duration::from_secs(48 * 3600);
/// How long a failure post may list fewer jobs in its thread than it counts before it is handled as it is.
const LIST_WAIT: Duration = Duration::from_secs(300);
const STATE_FILE: &str = "job_notices.json";

pub(crate) fn register(
  registry: &mut RuntimeHooks,
  handles: &Late<Handles>,
) -> Result<(), HookError> {
  let handles = handles.clone();
  registry.scheduled_handler(HANDLER, move |features, args| {
    let handles = handles.get();
    Box::pin(async move { run(features, &handles, args, SystemTime::now()).await })
  })
}

/// The task's `handler_args`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
  /// The id of the channel the alerts are posted in.
  channel: String,
  /// The user id or bot id of the bot that posts them.
  bot: String,
  /// The login that a post with its notification switched off names.
  account: String,
  /// The Slack user id of the person behind the account: posts that notify mention it, and replies mention it.
  person: String,
}

/// The stored position: the newest post of `channel` that is finished.
#[derive(Serialize, Deserialize)]
struct Position {
  channel: String,
  position: String,
}

/// An alert post that is ready to be handled.
struct Ready {
  ts: String,
  text: String,
  muted: bool,
  jobs: Vec<Job>,
  /// The jobs a failure post counts and its thread does not list.
  unlisted: usize,
  replies: Vec<Value>,
}

/// One message of the channel history, in posting order.
struct Seen {
  ts: String,
  alert: Option<Ready>,
}

/// Why a job whose logs name `count` sessions, other than exactly one, has no session to take it.
fn refusal_text(count: usize) -> &'static str {
  if count == 0 { "no session submitted it" } else { "several sessions submitted it" }
}

async fn run(
  features: Arc<FeatureContext>,
  handles: &Handles,
  args: Map<String, Value>,
  now: SystemTime,
) -> Result<String> {
  let settings: Settings =
    serde_json::from_value(Value::Object(args)).context("job_notices handler_args")?;
  let config = features.config.get()?;
  let state_path = config.charliebot_home.join(STATE_FILE);
  let position = match read_position(&state_path)? {
    Some(stored) if stored.channel == settings.channel => stored.position,
    // The first fire starts at the present: posts before it were already seen by a person.
    _ => {
      let present = format!("{:.6}", now.duration_since(UNIX_EPOCH)?.as_secs_f64());
      store_position(&state_path, &settings.channel, &present)?;
      return Ok(String::new());
    }
  };
  let client = SlackClient::from_features(&features)?;
  let seen = read_channel(&client, &settings, &position, now).await?;

  let jobs: Vec<Job> = seen
    .iter()
    .filter_map(|seen| seen.alert.as_ref())
    .flat_map(|alert| alert.jobs.clone())
    .collect();
  let found = match seen.iter().find_map(|seen| seen.alert.as_ref()) {
    Some(oldest) => {
      let since = posted_at(&oldest.ts)?.checked_sub(LOOKBACK).unwrap_or(UNIX_EPOCH);
      let sessions_dir = config.sessions_dir();
      tokio::task::spawn_blocking(move || lookup::submitters(&sessions_dir, &jobs, since)).await??
    }
    None => Default::default(),
  };

  let mut lines = Vec::new();
  let mut unsaved = None;
  for Seen { ts, alert } in seen {
    let Some(alert) = alert else {
      unsaved = Some(ts);
      continue;
    };
    lines.extend(handle(&features, handles, &client, &settings, alert, &found).await?);
    store_position(&state_path, &settings.channel, &ts)?;
    unsaved = None;
  }
  if let Some(ts) = unsaved {
    store_position(&state_path, &settings.channel, &ts)?;
  }
  Ok(lines.join("\n"))
}

/// The messages after `position`, oldest first. The list ends before a failure post whose thread still lacks jobs, so
/// the next fire reads it again.
async fn read_channel(
  client: &SlackClient,
  settings: &Settings,
  position: &str,
  now: SystemTime,
) -> Result<Vec<Seen>> {
  let mut messages = client.get_channel_history(&settings.channel, position).await?;
  messages.reverse();
  let mut seen = Vec::new();
  for message in messages {
    let ts =
      message.get("ts").and_then(Value::as_str).context("a history message has no ts")?.to_string();
    let Some(Alert { kind, muted }) =
      post::read_alert(&message, &settings.bot, &settings.account, &settings.person)
    else {
      seen.push(Seen { ts, alert: None });
      continue;
    };
    let (jobs, unlisted, replies) = match kind {
      Kind::Idle(job) => (vec![job], 0, None),
      Kind::Failed(count) => {
        let replies = client.get_thread_replies(&settings.channel, &ts).await?;
        let jobs = post::listed_jobs(&replies, &settings.bot);
        let unlisted = count.saturating_sub(jobs.len());
        if unlisted > 0 && now.duration_since(posted_at(&ts)?).unwrap_or_default() < LIST_WAIT {
          break;
        }
        (jobs, unlisted, Some(replies))
      }
    };
    let text = message.get("text").and_then(Value::as_str).unwrap_or_default().to_string();
    let replies = replies.unwrap_or_default();
    seen.push(Seen {
      ts: ts.clone(),
      alert: Some(Ready { ts, text, muted, jobs, unlisted, replies }),
    });
  }
  Ok(seen)
}

/// Wakes the sessions of one post and reports the rest in its thread. Returns one log line for each job.
async fn handle(
  features: &FeatureContext,
  handles: &Handles,
  client: &SlackClient,
  settings: &Settings,
  alert: Ready,
  found: &HashMap<String, BTreeSet<String>>,
) -> Result<Vec<String>> {
  let mut wakes: BTreeMap<&str, Vec<&Job>> = BTreeMap::new();
  let mut unrouted: Vec<(&Job, &'static str)> = Vec::new();
  for job in &alert.jobs {
    let sessions = found.get(&lookup::key(job));
    match sessions.map(|sessions| sessions.iter().collect::<Vec<_>>()).as_deref() {
      Some([session]) => match unavailable(features, session).await? {
        Some(reason) => unrouted.push((job, reason)),
        None => wakes.entry(session).or_default().push(job),
      },
      other => unrouted.push((job, refusal_text(other.map_or(0, <[_]>::len)))),
    }
  }

  let mut outcomes = Vec::new();
  if !wakes.is_empty() {
    let link = client.get_permalink(&settings.channel, &alert.ts).await?;
    for (session, jobs) in wakes {
      if let Some(reason) = unavailable(features, session).await? {
        unrouted.extend(jobs.into_iter().map(|job| (job, reason)));
        continue;
      }
      let input_id = format!("job-notice:{}:{}", settings.channel, alert.ts);
      let woken = handles
        .triggers
        .admit_wake(session, &input_id, &wake_text(&alert.text, &link, &jobs))
        .await?;
      // Dispatch can retain the input as history if the task closed during admission.
      let reason =
        if woken { unavailable(features, session).await? } else { Some("its session is archived") };
      for job in jobs {
        if let Some(reason) = reason {
          unrouted.push((job, reason));
        } else {
          outcomes.push((job.label(), format!("woke session {session}")));
        }
      }
    }
  }

  let mut reasons: Vec<String> =
    unrouted.iter().map(|(job, reason)| format!("job {}: {reason}", job.label())).collect();
  if alert.unlisted > 0 {
    reasons.push(format!("{} job(s) are not listed in the thread", alert.unlisted));
  }
  let told = if alert.muted { "told in the thread" } else { "left to the post's mention" };
  if alert.muted && !reasons.is_empty() {
    let reply = format!("<@{}> {}", settings.person, reasons.join("; "));
    post_once(client, settings, &alert, &reply).await?;
  }
  outcomes.extend(unrouted.iter().map(|(job, reason)| (job.label(), format!("{reason}, {told}"))));
  if alert.unlisted > 0 {
    outcomes.push((format!("{} unlisted", alert.unlisted), told.to_string()));
  }
  Ok(
    outcomes
      .into_iter()
      .map(|(job, outcome)| {
        tracing::info!(post = %alert.ts, job = %job, outcome = %outcome, "job_notice_handled");
        format!("post {} job {job}: {outcome}", alert.ts)
      })
      .collect(),
  )
}

/// Why `session_id` cannot take a turn, or None when it can.
async fn unavailable(features: &FeatureContext, session_id: &str) -> Result<Option<&'static str>> {
  let store = &features.store;
  let meta = match store.load_task_meta(session_id).await {
    Ok(meta) => meta,
    Err(StoreError::NotFound(_)) => return Ok(Some("its session no longer exists")),
    Err(error) => return Err(error.into()),
  };
  let state = store.task_state(session_id)?;
  Ok(if meta.status == SessionStatus::Archived || state == "archived" {
    Some("its session is archived")
  } else if state != "open" {
    Some("its session is closed")
  } else if store.closed_ancestor_blocker(session_id)?.is_some() {
    Some("its session is under a closed parent")
  } else {
    None
  })
}

fn wake_text(post: &str, link: &str, jobs: &[&Job]) -> String {
  let mut text = format!(
    "job-notice: a training alert names a job that this session submitted.\nPost: {post}\nLink: {link}"
  );
  for job in jobs {
    let detail = if job.line.is_empty() { String::new() } else { format!(" ({})", job.line) };
    text.push_str(&format!("\nJob: {}{detail}", job.label()));
  }
  text
    .push_str("\nFind out why, act within your own goal, and leave the result in your own record.");
  text
}

/// Posts `reply` in the alert's thread unless a reply with this post's key is there already: an earlier fire may have
/// posted it and then failed.
async fn post_once(
  client: &SlackClient,
  settings: &Settings,
  alert: &Ready,
  reply: &str,
) -> Result<()> {
  // An idle post's thread was not read yet.
  let read;
  let replies = if alert.replies.is_empty() {
    read = client.get_thread_replies(&settings.channel, &alert.ts).await?;
    &read
  } else {
    &alert.replies
  };
  let key = format!("job-notice:{}:{}", settings.channel, alert.ts);
  if replies.iter().any(|message| {
    message.pointer("/metadata/event_payload/key").and_then(Value::as_str) == Some(&key)
  }) {
    return Ok(());
  }
  // No session posts this reply, so no listened place skips it as its own.
  client.post_message(&settings.channel, reply, Some(alert.ts.as_str()), &key, "").await?;
  Ok(())
}

fn posted_at(ts: &str) -> Result<SystemTime> {
  let seconds: f64 = ts.parse().with_context(|| format!("message ts {ts}"))?;
  Ok(UNIX_EPOCH + Duration::from_secs_f64(seconds))
}

fn read_position(path: &Path) -> Result<Option<Position>> {
  match std::fs::read_to_string(path) {
    Ok(text) => {
      Ok(Some(serde_json::from_str(&text).with_context(|| format!("read {}", path.display()))?))
    }
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
    Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
  }
}

fn store_position(path: &Path, channel: &str, position: &str) -> Result<()> {
  let record = Position { channel: channel.to_string(), position: position.to_string() };
  fsutil::atomic_write_text_synced(path, &serde_json::to_string(&record)?)
    .with_context(|| format!("write {}", path.display()))
}
