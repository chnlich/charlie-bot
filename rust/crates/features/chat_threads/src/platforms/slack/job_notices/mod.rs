//! The `job_notices` scheduled handler: hands a training job's alert in a Slack channel to the session
//! that submitted the job, or to the fallback session when no session can take it. A task file that names
//! the handler turns it on, and its `handler_args` are the whole configuration.
//!
//! Each fire reads the channel from the stored position. A post is finished when each of its jobs woke its
//! session or the fallback session, and only then the position moves past it. A repeat of a half-finished
//! post adds nothing: a wake has a fixed input id. The handler reads Slack and wakes sessions; it posts
//! nothing itself.

mod lookup;
mod post;
mod submit_output;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::ErrorKind;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow};
use charliebot_core::fsutil;
use charliebot_services::{FeatureContext, HookError, Late, RuntimeHooks};
use charliebot_session_api::Handles;
use charliebot_store::StoreError;
use charliebot_store::metadata::{SessionStatus, TaskProfile};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use self::post::{Job, Kind};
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
  registry.output_keys(submit_output::job_keys)?;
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
  /// The Slack user id of the person behind the account: a post that mentions it is a post that names it.
  person: String,
  /// The session that takes the jobs no submitting session can take, once per post.
  fallback: String,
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
  jobs: Vec<Job>,
  /// The jobs a failure post counts and its thread does not list.
  unlisted: usize,
}

/// One message of the channel history, in posting order.
struct Seen {
  ts: String,
  alert: Option<Ready>,
}

/// A job bound for one session's wake, and the ended worker it reached the session through, if any.
struct Wake<'a> {
  job: &'a Job,
  via: Option<String>,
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
  let mut seen = read_channel(&client, &settings, &position, now).await?;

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

  // A job the submit output left open may still be named by a session's launch or trigger records.
  // A warning's name sits in its thread replies: read them only for a post that has an open job without one.
  let mut any_open = false;
  for message in seen.iter_mut() {
    let Some(alert) = message.alert.as_mut() else { continue };
    let mut nameless_open = false;
    for job in &alert.jobs {
      if !found.contains_key(&lookup::key(job)) {
        any_open = true;
        nameless_open |= job.name.is_none();
      }
    }
    if !nameless_open {
      continue;
    }
    let replies = client.get_thread_replies(&settings.channel, &alert.ts).await?;
    for (id, name) in post::reply_names(&replies, &settings.bot) {
      for job in alert.jobs.iter_mut() {
        if job.name.is_none() && job.id == id && !found.contains_key(&lookup::key(job)) {
          job.name = Some(name.clone());
        }
      }
    }
  }

  // One record scan covers every post's open jobs; each post keeps only the hits inside its own window.
  let hits = if any_open {
    let open: Vec<Job> = seen
      .iter()
      .filter_map(|message| message.alert.as_ref())
      .flat_map(|alert| alert.jobs.iter())
      .filter(|job| !found.contains_key(&lookup::key(job)))
      .cloned()
      .collect();
    let alerts: Vec<&Ready> = seen.iter().filter_map(|message| message.alert.as_ref()).collect();
    let (Some(first), Some(last)) = (alerts.first(), alerts.last()) else {
      return Err(anyhow!("an open job without an alert post"));
    };
    let since = posted_at(&first.ts)?.checked_sub(LOOKBACK).unwrap_or(UNIX_EPOCH);
    let until = posted_at(&last.ts)?;
    let sessions_dir = config.sessions_dir();
    tokio::task::spawn_blocking(move || lookup::record_hits(&sessions_dir, &open, since, until))
      .await??
  } else {
    Default::default()
  };
  let mut recorded_maps = Vec::with_capacity(seen.len());
  for message in &seen {
    let Some(alert) = &message.alert else {
      recorded_maps.push(HashMap::new());
      continue;
    };
    let until = posted_at(&alert.ts)?;
    let since = until.checked_sub(LOOKBACK).unwrap_or(UNIX_EPOCH);
    let keys: BTreeSet<String> = alert
      .jobs
      .iter()
      .filter(|job| !found.contains_key(&lookup::key(job)))
      .map(lookup::key)
      .collect();
    recorded_maps.push(lookup::recorded(&hits, &keys, since, until));
  }

  let mut lines = Vec::new();
  let mut unsaved = None;
  for (Seen { ts, alert }, recorded) in seen.into_iter().zip(recorded_maps) {
    let Some(alert) = alert else {
      unsaved = Some(ts);
      continue;
    };
    lines.extend(handle(&features, handles, &client, &settings, alert, &found, &recorded).await?);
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
    let Some(kind) = post::read_alert(&message, &settings.bot, &settings.account, &settings.person)
    else {
      seen.push(Seen { ts, alert: None });
      continue;
    };
    let (jobs, unlisted) = match kind {
      Kind::Jobs(jobs) => (jobs, 0),
      Kind::Failed(count) => {
        let replies = client.get_thread_replies(&settings.channel, &ts).await?;
        let jobs = post::listed_jobs(&replies, &settings.bot);
        let unlisted = count.saturating_sub(jobs.len());
        if unlisted > 0 && now.duration_since(posted_at(&ts)?).unwrap_or_default() < LIST_WAIT {
          break;
        }
        (jobs, unlisted)
      }
    };
    let text = message.get("text").and_then(Value::as_str).unwrap_or_default().to_string();
    seen.push(Seen { ts: ts.clone(), alert: Some(Ready { ts, text, jobs, unlisted }) });
  }
  Ok(seen)
}

/// Wakes the sessions of one post, and the fallback session for the jobs none could take. Returns one
/// log line for each job. An error leaves the position before this post, so the next fire repeats it.
async fn handle(
  features: &FeatureContext,
  handles: &Handles,
  client: &SlackClient,
  settings: &Settings,
  alert: Ready,
  found: &HashMap<String, BTreeSet<String>>,
  recorded: &HashMap<String, BTreeSet<String>>,
) -> Result<Vec<String>> {
  let mut wakes: BTreeMap<String, Vec<Wake>> = BTreeMap::new();
  let mut unrouted: Vec<(&Job, String)> = Vec::new();
  for job in &alert.jobs {
    let key = lookup::key(job);
    let from_log = found.get(&key);
    let sessions = from_log.or_else(|| recorded.get(&key));
    match sessions.map(|sessions| sessions.iter().collect::<Vec<_>>()).as_deref() {
      Some([session]) => match unavailable(features, session).await? {
        None => wakes.entry(session.to_string()).or_default().push(Wake { job, via: None }),
        Some(reason) => match ended_worker_parent(features, session).await? {
          Some(parent) => match unavailable(features, &parent).await? {
            None => {
              wakes.entry(parent).or_default().push(Wake { job, via: Some(session.to_string()) })
            }
            Some(why) => unrouted.push((
              job,
              format!("{reason}: {session}; its parent {parent} cannot take a turn ({why})"),
            )),
          },
          None => unrouted.push((job, format!("{reason}: {session}"))),
        },
      },
      Some(many) => {
        let sessions = many.iter().map(|session| session.as_str()).collect::<Vec<_>>().join(", ");
        let reason = if from_log.is_some() {
          format!("several sessions submitted it: {sessions}")
        } else {
          format!("several sessions' records name it: {sessions}")
        };
        unrouted.push((job, reason));
      }
      None => unrouted.push((job, "no session submitted it".to_string())),
    }
  }

  let mut outcomes = Vec::new();
  let link = if !wakes.is_empty() || !unrouted.is_empty() || alert.unlisted > 0 {
    Some(client.get_permalink(&settings.channel, &alert.ts).await?)
  } else {
    None
  };
  let posted = posted_line(posted_at(&alert.ts)?);
  if let Some(link) = &link {
    for (session, jobs) in wakes {
      if let Some(reason) = unavailable(features, &session).await? {
        unrouted.extend(jobs.into_iter().map(|wake| (wake.job, format!("{reason}: {session}"))));
        continue;
      }
      let input_id = format!("job-notice:{}:{}", settings.channel, alert.ts);
      let wake_jobs = jobs.iter().map(|wake| wake.job).collect::<Vec<_>>();
      let woken = handles
        .triggers
        .admit_wake(&session, &input_id, &wake_text(&alert.text, &posted, link, &wake_jobs))
        .await?;
      // Dispatch can retain the input as history if the task closed during admission.
      let reason = if woken {
        unavailable(features, &session).await?
      } else {
        Some("its session is archived")
      };
      for wake in jobs {
        if let Some(reason) = reason {
          unrouted.push((wake.job, format!("{reason}: {session}")));
        } else {
          let outcome = match &wake.via {
            Some(worker) => format!("woke session {session} (parent of ended worker {worker})"),
            None => format!("woke session {session}"),
          };
          outcomes.push((wake.job.label(), outcome));
        }
      }
    }
  }

  if !unrouted.is_empty() || alert.unlisted > 0 {
    let fallback = settings.fallback.as_str();
    if let Some(reason) = unavailable(features, fallback).await? {
      return Err(anyhow!(
        "the job_notices fallback session {fallback} cannot take a turn: {reason}"
      ));
    }
    let input_id = format!("job-notice:{}:{}:fallback", settings.channel, alert.ts);
    let link = link.as_deref().unwrap_or_default();
    let text = fallback_text(&alert.text, &posted, link, &unrouted, alert.unlisted);
    let woken = handles
      .triggers
      .admit_wake(fallback, &input_id, &text)
      .await
      .with_context(|| format!("wake the job_notices fallback session {fallback}"))?;
    // Dispatch can retain the input as history if the task closed during admission.
    let blocked =
      if woken { unavailable(features, fallback).await? } else { Some("its session is archived") };
    if let Some(reason) = blocked {
      return Err(anyhow!(
        "the job_notices fallback session {fallback} cannot take a turn: {reason}"
      ));
    }
    let outcome = format!("woke fallback session {fallback}");
    outcomes
      .extend(unrouted.iter().map(|(job, reason)| (job.label(), format!("{reason}, {outcome}"))));
    if alert.unlisted > 0 {
      outcomes.push((format!("{} unlisted", alert.unlisted), outcome));
    }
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

/// The parent of `session_id` when it is a worker whose task has ended, else None. An ended worker cannot
/// take a turn; the job goes to the manager that ran it.
async fn ended_worker_parent(
  features: &FeatureContext,
  session_id: &str,
) -> Result<Option<String>> {
  let meta = match features.store.load_task_meta(session_id).await {
    Ok(meta) => meta,
    Err(StoreError::NotFound(_)) => return Ok(None),
    Err(error) => return Err(error.into()),
  };
  if meta.profile != TaskProfile::Worker {
    return Ok(None);
  }
  // An open worker is blocked for another reason, such as a closed ancestor; it has not ended.
  if meta.status != SessionStatus::Archived && features.store.task_state(session_id)? == "open" {
    return Ok(None);
  }
  Ok(meta.task_parent_id)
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

/// When the post was made. The clock times in a post carry no zone, so a woken session counts the time
/// left before a cancel from this one.
fn posted_line(posted: SystemTime) -> String {
  format!(
    "Posted: {} (a clock time in the post is in the alert bot's time zone)",
    DateTime::<Utc>::from(posted).format("%Y-%m-%d %H:%M UTC")
  )
}

fn wake_text(post: &str, posted: &str, link: &str, jobs: &[&Job]) -> String {
  let mut text = format!(
    "job-notice: a training alert names a job that this session submitted.\nPost: {post}\n{posted}\nLink: {link}"
  );
  for job in jobs {
    let detail = if job.line.is_empty() { String::new() } else { format!(" ({})", job.line) };
    text.push_str(&format!("\nJob: {}{detail}", job.label()));
  }
  text
    .push_str("\nFind out why, act within your own goal, and leave the result in your own record.");
  text
}

fn fallback_text(
  post: &str,
  posted: &str,
  link: &str,
  unrouted: &[(&Job, String)],
  unlisted: usize,
) -> String {
  let mut text = format!(
    "job-notice: a training alert names jobs that no session could take.\nPost: {post}\n{posted}\nLink: {link}"
  );
  for (job, reason) in unrouted {
    text.push_str(&format!("\nJob: {} ({reason})", job.label()));
  }
  if unlisted > 0 {
    text.push_str(&format!("\n{unlisted} job(s) are not listed in the post's thread"));
  }
  text
    .push_str("\nFind out why, act within your own goal, and leave the result in your own record.");
  text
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
