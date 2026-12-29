//! The server-start arm of idle compaction. A restart finds each Claude manager session that a round left idle, and arms
//! its idle timer from the session's stored last request time, as the round's end would have armed it.

use std::future::Future;
use std::io::ErrorKind;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use anyhow::Context;
use charliebot_agents::model_pool;
use charliebot_core::config::CharlieBotConfig;
use charliebot_services::Late;
use charliebot_services::hooks::{Phase, Service, ServiceContext};
use charliebot_services::service_task::cancel_and_wait;
use charliebot_store::metadata::{SessionMetadata, SessionStatus, TaskProfile};
use futures_util::future::BoxFuture;
use serde_json::Value;
use tokio::task::JoinHandle;

use crate::task_runtime::TaskRuntime;
use crate::worker_idle_compaction;

/// The age past which a request's cache has expired. It mirrors the Claude compaction's cache TTL, which this crate
/// cannot name in production code; a test pins the two equal.
pub const IDLE_CACHE_WINDOW: Duration = Duration::from_secs(60 * 60);

/// The margin past `IDLE_CACHE_WINDOW` beyond which a chat log holds no live request: the log is appended on every
/// request, so a log untouched for longer than the window plus this margin predates any request inside the window.
const CHAT_LOG_SLACK: Duration = Duration::from_secs(5 * 60);

/// The service that arms the idle timers of the sessions a restart found idle, after the first session list.
pub struct IdleCompactionStartupService {
  runtime: Late<TaskRuntime>,
  /// The background scan that `start` spawned, which `stop` cancels when it is still running.
  task: Mutex<Option<JoinHandle<()>>>,
}

impl IdleCompactionStartupService {
  /// The service over the task objects it arms through.
  pub fn new(runtime: Late<TaskRuntime>) -> Self {
    Self { runtime, task: Mutex::new(None) }
  }

  /// Spawns `scan` on a background task and returns at once. A failed scan logs an error.
  fn start_scan<'a>(
    &'a self,
    scan: impl Future<Output = anyhow::Result<()>> + Send + 'static,
  ) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move {
      let task = tokio::spawn(async move {
        if let Err(error) = scan.await {
          tracing::error!(error = ?error, "idle_compaction_startup_failed");
        }
      });
      *self.task.lock().expect("the startup scan task lock is never poisoned") = Some(task);
      Ok(())
    })
  }
}

impl Service for IdleCompactionStartupService {
  fn name(&self) -> &'static str {
    "idle_compaction_startup"
  }

  fn phase(&self) -> Phase {
    Phase::Ready
  }

  /// The scan runs in the background after the first session list (`startup_deferral`): it reads whole
  /// chat logs. A failed scan leaves the timers unarmed until the
  /// sessions' next rounds; the server keeps starting.
  fn start<'a>(&'a self, _context: ServiceContext) -> BoxFuture<'a, anyhow::Result<()>> {
    let runtime = self.runtime.get();
    self.start_scan(async move {
      if !runtime.features.services.wait_deferred_reads().await {
        return Ok(());
      }
      arm_startup_timers(&runtime).await
    })
  }

  /// Cancels the background scan when the server stops before it finishes.
  fn stop<'a>(&'a self) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move {
      let task = self.task.lock().expect("the startup scan task lock is never poisoned").take();
      if let Some(task) = task {
        cancel_and_wait(task).await?;
      }
      Ok(())
    })
  }
}

/// Arms the idle timers of the Claude manager sessions that are idle now. A session whose own check fails logs a
/// warning and is skipped; the scan fails only when the config or the session list cannot be read.
pub async fn arm_startup_timers(runtime: &TaskRuntime) -> anyhow::Result<()> {
  let cfg = runtime.features.config.get()?;
  let now = SystemTime::now();
  for meta in runtime.features.store.list_sessions_readonly(SessionStatus::Active)? {
    let armed = match meta.profile {
      TaskProfile::Manager => arm_session(runtime, &cfg, now, &meta).await,
      TaskProfile::Worker => worker_idle_compaction::arm_startup_session(runtime, &meta).await,
    };
    if let Err(error) = armed {
      tracing::warn!(session_id = %meta.id, error = ?error, "idle_compaction_startup_session_skipped");
    }
  }
  Ok(())
}

/// Arms `meta`'s idle timer when it is a Claude manager session that last ran on its current member and is idle now.
async fn arm_session(
  runtime: &TaskRuntime,
  cfg: &Arc<CharlieBotConfig>,
  now: SystemTime,
  meta: &SessionMetadata,
) -> anyhow::Result<()> {
  if meta.backend.is_empty() {
    return Ok(());
  }
  if meta.cc_session_id.as_deref().is_none_or(str::is_empty) {
    return Ok(());
  }
  let (member, rewrite_record) = startup_member(cfg, meta)?;
  let option = cfg
    .get_backend_option(&member)
    .with_context(|| format!("backend option {member} is not configured"))?;
  let lifecycle = runtime.features.hooks.lifecycle_for(&option.backend_type)?;
  // A session whose last round ran on another member was switched before the restart: its cache is on that member.
  if !lifecycle.supports_idle_compaction()
    || meta.native_backend.as_deref() != Some(member.as_str())
  {
    return Ok(());
  }
  if runtime.queue.session_is_busy(&meta.id) || runtime.adapter.drives_session(&meta.id) {
    return Ok(());
  }
  if !chat_log_within_window(runtime, &meta.id, now)? {
    return Ok(());
  }
  if rewrite_record {
    // The fire check resolves the session's member from its record, so the record names the member the timer arms on.
    model_pool::set_current_member(&runtime.features, &meta.id, &member).await?;
  }
  runtime
    .queue
    .arm_idle_for_session(
      Arc::clone(&runtime.features),
      Arc::clone(cfg),
      &meta.id,
      &meta.backend,
      &member,
    )
    .await
}

/// The member a restart arms a session's idle timer on, and whether the session's record must be rewritten to it first.
/// A pool session whose recorded member its pool lists arms on that member, as `model_pool::current_member_id` resolves
/// it. A recorded member that is missing or unlisted is replaced by the option the session's last round ran on, when
/// its pool lists that option: that round's cache is on that option. Any other pool session is refused, and the refusal
/// names the recorded member that `backends.pools` no longer lists.
fn startup_member(
  cfg: &CharlieBotConfig,
  meta: &SessionMetadata,
) -> anyhow::Result<(String, bool)> {
  let backend = model_pool::session_backend_id_or_default(cfg, meta)?;
  let Some(pool) = cfg.backends.pool(&backend) else {
    return Ok((backend, false));
  };
  let lists = |option_id: &str| pool.members.iter().any(|member| member.backend == option_id);
  let recorded =
    meta.extra(model_pool::POOL_MEMBER_FIELD).and_then(Value::as_str).filter(|id| !id.is_empty());
  if let Some(member) = recorded.filter(|id| lists(id)) {
    return Ok((member.to_string(), false));
  }
  if let Some(last_round) = meta.native_backend.as_deref().filter(|id| lists(id)) {
    return Ok((last_round.to_string(), true));
  }
  match recorded {
    Some(recorded) => Err(anyhow::anyhow!(
      "session backend '{backend}' records {} '{recorded}', which {} backends.pools no longer lists",
      model_pool::POOL_MEMBER_FIELD,
      cfg.config_file_name()
    )),
    None => Err(anyhow::anyhow!(
      "session backend '{backend}' has no recorded {}, and its last round ran on no member that backends.pools lists",
      model_pool::POOL_MEMBER_FIELD
    )),
  }
}

/// Whether the session's chat log was written recently enough to hold a request inside the cache window. A session
/// without a chat log has no request to arm from. A log that a reattached live run wrote after `now` was sampled is
/// as recent as one written at `now`.
fn chat_log_within_window(
  runtime: &TaskRuntime,
  session_id: &str,
  now: SystemTime,
) -> anyhow::Result<bool> {
  let path = runtime.features.store.chat_events_path(session_id);
  let modified = match std::fs::metadata(&path) {
    Ok(metadata) => metadata.modified()?,
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
    Err(error) => {
      return Err(error).with_context(|| format!("reading the chat log at {}", path.display()));
    }
  };
  let age = now.duration_since(modified).unwrap_or(Duration::ZERO);
  Ok(age <= IDLE_CACHE_WINDOW + CHAT_LOG_SLACK)
}

#[cfg(test)]
mod tests;
