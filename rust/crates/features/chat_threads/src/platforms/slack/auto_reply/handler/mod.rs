//! The Slack auto-reply's cron handler. Every run finds the messages sent to the operator, decides each burst that is due,
//! and writes the result to the one session that an enabled cron task binds to [`HANDLER`]. The task's `enabled` flag is
//! the switch: with no enabled task, a run searches nothing. A burst is due 30 minutes after its last message. Up to 60
//! minutes after it, a decided burst goes out by itself where the config allows; up to 24 hours after it, the decision is
//! a draft only; after that the burst is ignored.
//! From 35 minutes until the hour, a pending decision can send an interim sentence once the audience
//! is internal and the classifier has established that the sender needs a reply.

mod asker;
mod bot;
mod context;
mod gate;
mod guard;
mod intake;
mod log;
mod place;
mod policy;
mod posts;
mod seen;
mod sessions;
#[cfg(test)]
mod tests;
mod unread;

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use charliebot_core::config::CharlieBotConfig;
use charliebot_services::AutoReplyStatus;
use charliebot_services::auto_reply::AutomaticState;
use charliebot_services::{FeatureContext, HookError, Late, RuntimeHooks};
use charliebot_tasks::task_runtime::TaskRuntime;
use context::Run;
use policy::{HANDLER, SEARCH_BACK_SECS};
use tokio::sync::OnceCell;
use tokio::time::Instant;

use super::backfill::{Range, trigger_messages};
use super::pipeline::Pipeline;
use super::read_counts;
use super::ts::SlackTs;
use crate::platforms::slack::config;

/// Registers the cron handler, which runs for the one session an enabled task binds to it, and the automatic-send
/// state that the list page's header reads.
pub fn register(registry: &mut RuntimeHooks, tasks: &Late<TaskRuntime>) -> Result<(), HookError> {
  let handler_tasks = tasks.clone();
  registry.scheduled_handler(HANDLER, move |features, _args| {
    let handler_tasks = handler_tasks.clone();
    Box::pin(async move { run(&features, &handler_tasks.get()).await })
  })?;
  registry.register_auto_reply_status(Arc::new(Status))
}

/// The cron handler. Returns the run's news: one line per action, including interim posts, or an empty string when it wrote
/// nothing, which the scheduler then leaves out of the session log.
pub async fn run(features: &Arc<FeatureContext>, tasks: &TaskRuntime) -> Result<String> {
  run_at(features, tasks, SlackTs::from_secs(unix_now()?)).await
}

/// One run at the clock `now`: the same as [`run`], with the clock given by the caller.
pub(crate) async fn run_at(
  features: &Arc<FeatureContext>,
  tasks: &TaskRuntime,
  now: SlackTs,
) -> Result<String> {
  let started = Instant::now();
  let Some(session) = sessions::bound_session(features)? else {
    return Ok(String::new());
  };
  let cfg = features.config.get()?;
  read_counts::counted(async {
    let news = run_counted(features, tasks, &cfg, &session, now, started).await;
    read_counts::log_run(started.elapsed());
    news
  })
  .await
}

/// Opens the run's reader and decides its triggers. Once the reader is open, the run ends with its log line, failed or
/// not.
async fn run_counted(
  features: &Arc<FeatureContext>,
  tasks: &TaskRuntime,
  cfg: &CharlieBotConfig,
  session: &str,
  now: SlackTs,
  started: Instant,
) -> Result<String> {
  let pipeline = Pipeline::open_with(
    cfg,
    Arc::clone(&features.hooks),
    &features.services.agent_base.values,
    Arc::clone(&tasks.pool),
  )
  .await?;
  decide_all(features, session, now, started, &pipeline).await
}

async fn decide_all(
  features: &Arc<FeatureContext>,
  session: &str,
  now: SlackTs,
  started: Instant,
  pipeline: &Pipeline<'_>,
) -> Result<String> {
  let range = Range::between(now.minus_secs(SEARCH_BACK_SECS), now.plus_secs(1))?;
  let triggers = trigger_messages(pipeline, &range).await?;
  let run = Run {
    features,
    session,
    now,
    started,
    pipeline,
    searched: OnceCell::new(),
    bot_user: OnceCell::new(),
    authors: Default::default(),
    posted: Mutex::new(Vec::new()),
    triggers: &triggers,
    interims: Default::default(),
    handled: Mutex::new(HashSet::new()),
  };
  let known = log::read(features, session)?;
  let mut news = Vec::new();
  for trigger in &triggers {
    match intake::decide_trigger(&run, &known, trigger, &mut news).await {
      Ok(line) => news.extend(line),
      Err(error) => {
        let text = format!("{error:#}");
        tracing::warn!(event = "slack_auto_reply_burst_failed", error = %text, "a burst failed; the next run tries it");
      }
    }
  }
  news.extend(seen::run(&run).await?);
  Ok(news.join("\n"))
}

/// The list page's view of the automatic-send state: whether the session's cron task is enabled, and the places whose
/// drafts the program sends by itself. Read from the task files and the config on each call.
struct Status;

impl AutoReplyStatus for Status {
  fn automatic(&self, features: &FeatureContext, session: &str) -> Result<AutomaticState> {
    let enabled = sessions::is_bound(features, session)?;
    let cfg = features.config.get()?;
    Ok(AutomaticState { enabled, places: config::auto_send_places(&cfg) })
  }
}

fn unix_now() -> Result<i64> {
  let secs = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
  Ok(i64::try_from(secs)?)
}
