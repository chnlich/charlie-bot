//! Delayed and watched task triggers.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::Duration;

use anyhow::{Context, anyhow};
use charliebot_core::env_switch;
use charliebot_core::io_ledger;
use charliebot_core::logging::TRIGGERS_LOG_TARGET;
use charliebot_core::ssh::SSH_PROGRAM;
use charliebot_core::{event_types, text_repr};
use charliebot_services::hooks::FeatureContext;
use charliebot_services::startup_timing::SlowBootStep;
use charliebot_store::control_events::ACTOR_SYSTEM;
use charliebot_store::metadata::UtcDateTime;
use charliebot_store::trigger_files::{
  self, PendingTrigger, TriggerStatus, WatchTarget, fresh_uuid,
};
use charliebot_store::{StoreError, layout};
use charliebot_tasks::completion::{PendingTriggerCancel, PendingTriggerCancelOutcome};
use charliebot_tasks::dispatch::Dispatcher;
use futures_util::future::{BoxFuture, join_all};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use time::format_description::well_known::Rfc3339;

use crate::end_record::SLURM_TERMINAL_STATES;
use crate::held_session::{self, HeldSessions, PRODUCTION_TIMING};
use crate::trigger_index::{self, TriggerIndex};
use crate::trigger_list;

mod delegate_start;
mod fire_log;
mod github_state;
mod github_watch;
mod idle;
mod launch_end;
mod local_verify;
pub(crate) mod login_watch;
mod model;
mod probe;
mod remote;
mod renewal_record;
mod routes;
mod session_scan;
mod target_labels;
mod wait;
mod wait_limits;
pub(crate) mod wake_retry;
pub(crate) mod walk_retry;
mod watch_renewal;
mod watch_targets;
pub use delegate_start::ClaimedStart;
use fire_log::log_remote_fired;
use github_state::GithubWatches;
use launch_end::{CommandEndFailed, CommandUnverified, timed_command_ends};
use local_verify::verify_local_pids;
pub use login_watch::LOGIN_WATCH_SOURCE;
pub use model::*;
use probe::{held_ssh_argv, pid_probe_command, pidfd_available, program_available};
use renewal_record::{CancelRecord, RenewalState, is_not_found};
pub use routes::{TriggerRouteState, routes};
use session_scan::{log_slow_trigger_recovery, read_session_triggers};
use target_labels::slurm_label;
pub use wait_limits::{MAX_TRIGGER_DELAY_SECONDS, MAX_WATCH_WAIT_SECONDS, max_delay_seconds};
use watch_targets::{remote_pid, slurm_job};

/// One session's trigger files, in newest-first creation order. The files are the state, so a
/// listing needs the store's session directory and no manager.
pub async fn list_session_triggers(
  features: &FeatureContext,
  session_id: &str,
) -> anyhow::Result<Vec<PendingTrigger>> {
  let directory = layout::triggers_dir(&features.store.session_dir(session_id));
  tokio::task::spawn_blocking(move || trigger_list::list(&directory))
    .await
    .context("trigger-file list task failed")?
}

/// `list_session_triggers` for a caller already on a blocking thread, through the same list
/// implementation.
pub fn list_session_triggers_sync(
  features: &FeatureContext,
  session_id: &str,
) -> anyhow::Result<Vec<PendingTrigger>> {
  trigger_list::list(&layout::triggers_dir(&features.store.session_dir(session_id)))
}

/// [`list_session_triggers_sync`] without the ended records, for a reader that shows live waits. The result can still
/// hold an ended record that is not moved yet, so the caller checks the status.
pub fn list_unended_session_triggers_sync(
  features: &FeatureContext,
  session_id: &str,
) -> anyhow::Result<Vec<PendingTrigger>> {
  trigger_list::list_unended(&layout::triggers_dir(&features.store.session_dir(session_id)))
}

/// The paragraph a successor's first prompt gains for the pending triggers of the session it
/// replaces: each trigger's message, what it waited for, and its latest fire time. Empty when the
/// session has no pending trigger. Internal idle checks stay out: they are the server's own
/// housekeeping, not waits the successor could register again.
pub async fn pending_waits_note(
  features: &FeatureContext,
  session_id: &str,
) -> anyhow::Result<String> {
  let triggers = list_session_triggers(features, session_id).await?;
  let mut pending = triggers
    .iter()
    .filter(|trigger| {
      trigger.status == TriggerStatus::Pending
        && !trigger.id.starts_with(trigger_files::IDLE_CHECK_PREFIX)
    })
    .collect::<Vec<_>>();
  // The soonest deadline first, with the file list's creation order among equal deadlines.
  pending.sort_by_key(|trigger| trigger.fire_at);
  if pending.is_empty() {
    return Ok(String::new());
  }
  let mut note = String::from("The session it replaces had pending triggers, cancelled with it:");
  for trigger in pending {
    let waited_for = if trigger.watch_targets.is_empty() {
      "a delay".to_string()
    } else {
      trigger.watch_targets.iter().map(target_labels::alive_label).collect::<Vec<_>>().join(", ")
    };
    note.push_str(&format!(
      "\n- \"{}\" — {waited_for} — latest {}",
      text_repr::one_line_text(&trigger.message),
      trigger.fire_at.to_str()
    ));
  }
  note.push_str(
    "\nDecide which still matter and register them again with `charliebot session trigger`.",
  );
  Ok(note)
}

impl TriggerManager {
  /// The one manager held in startup state.
  /// The feature context the manager reads the store, the config and the runtime services from.
  pub fn features(&self) -> &Arc<FeatureContext> {
    &self.features
  }

  pub fn new(features: Arc<FeatureContext>, dispatcher: Arc<Dispatcher>) -> TriggerManager {
    let features_home = features.store.config().charliebot_home.clone();
    let probe_programs = ProbePrograms { ssh: SSH_PROGRAM.to_string(), sacct: "sacct".to_string() };
    TriggerManager {
      features,
      dispatcher,
      tasks: StdMutex::new(HashMap::new()),
      create_locks: StdMutex::new(HashMap::new()),
      held: HeldSessions::new(
        env_switch::on_unless_off(held_session::USE_REMOTE_HELD_SESSION),
        held_ssh_argv(probe_programs.ssh.clone()),
        PRODUCTION_TIMING,
        &SLURM_TERMINAL_STATES,
      ),
      probe_programs,
      ssh_control_dir: None,
      github: GithubWatches::new(features_home),
      timing: Timing {
        remote_intervals: REMOTE_PROBE_INTERVALS.into_iter().map(Duration::from_secs).collect(),
        remote_plateau: Duration::from_secs(REMOTE_PROBE_PLATEAU_SECONDS),
        sacct_interval: Duration::from_secs(SACCT_POLL_INTERVAL_SECONDS),
        remote_sacct_grace: Duration::from_secs(REMOTE_SACCT_UNREACHABLE_GRACE_SECONDS),
        dormancy_interval: Duration::from_secs(DORMANCY_CHECK_SECONDS),
        noise_max_seconds: REMOTE_PROBE_NOISE_MAX_SECONDS,
        login_poll: login_watch::LOGIN_WATCH_POLL,
      },
      renewal: RenewalState::new(),
      delegate_runtime: OnceLock::new(),
    }
  }

  /// [`TriggerManager::create_trigger_with_delegate`] for a trigger that only wakes.
  #[allow(clippy::too_many_arguments)]
  pub async fn create_trigger(
    self: &Arc<Self>,
    session_id: &str,
    delay_seconds: i64,
    message: &str,
    watch_targets: Option<Vec<WatchTarget>>,
    probe_out: Option<&mut Map<String, Value>>,
    created_at: Option<UtcDateTime>,
    enforce_pending_limit: bool,
  ) -> Result<PendingTrigger, TriggerCreateError> {
    self
      .create_trigger_with_delegate(
        session_id,
        delay_seconds,
        message,
        watch_targets,
        probe_out,
        created_at,
        enforce_pending_limit,
        None,
      )
      .await
  }

  /// One trigger created: remote targets verified, the session limit enforced, the record
  /// persisted, and its waiter started. `delegate` is the delegate body the trigger starts when its command exits 0.
  #[allow(clippy::too_many_arguments)]
  pub async fn create_trigger_with_delegate(
    self: &Arc<Self>,
    session_id: &str,
    delay_seconds: i64,
    message: &str,
    watch_targets: Option<Vec<WatchTarget>>,
    probe_out: Option<&mut Map<String, Value>>,
    created_at: Option<UtcDateTime>,
    enforce_pending_limit: bool,
    delegate: Option<Value>,
  ) -> Result<PendingTrigger, TriggerCreateError> {
    let targets = watch_targets.unwrap_or_default();
    let dormancy = self.dormancy_reason(session_id).await.map_err(TriggerCreateError::Failure)?;
    if let Some(dormancy) = dormancy {
      return Err(TriggerCreateError::Archived(format!(
        "session {session_id} is archived ({dormancy}); trigger rejected"
      )));
    }

    if targets.iter().any(|target| matches!(target, WatchTarget::LocalPid { .. }))
      && !pidfd_available()
    {
      return Err(TriggerCreateError::Runtime(
        "pidfd_open unavailable: need Linux 5.3+ with kernel pidfd_open support".to_string(),
      ));
    }
    if targets.iter().any(|target| matches!(target, WatchTarget::SlurmJob { host: None, .. }))
      && !program_available(&self.probe_programs.sacct)
    {
      return Err(TriggerCreateError::Runtime(
        "sacct unavailable: cannot watch a SLURM job on a host without slurm".to_string(),
      ));
    }

    verify_local_pids(&targets).map_err(TriggerCreateError::Verify)?;
    self.verify_login_watches(&targets).await?;
    self.verify_github_watches(&targets).await?;
    let remote_pids = targets.iter().filter_map(remote_pid).collect::<Vec<_>>();
    let remote_slurm = targets
      .iter()
      .filter_map(slurm_job)
      .filter(|target| target.host.is_some())
      .collect::<Vec<_>>();
    // The id exists before the verifications because the verify ssh starts a pid-only target's end
    // recorder under it, and every verify's remote_ssh_started row names it. A refused registration
    // leaves a recorder that its own timeout bounds.
    let trigger_id = fresh_uuid();
    if !remote_pids.is_empty() {
      self
        .verify_remote_pids(&remote_pids, &trigger_id, delay_seconds)
        .await
        .map_err(TriggerCreateError::Verify)?;
    }

    let observed = if remote_slurm.is_empty() {
      Map::new()
    } else {
      self
        .verify_remote_slurm(&remote_slurm, &trigger_id)
        .await
        .map_err(TriggerCreateError::Verify)?
    };
    if let Some(probe_out) = probe_out {
      probe_out.extend(observed);
    }

    let fire_at = deadline_after(delay_seconds).map_err(TriggerCreateError::Failure)?;
    let _guard = self.creation_lock(session_id).await;

    if enforce_pending_limit {
      let pending = self.list_triggers(session_id).await.map_err(TriggerCreateError::Failure)?;
      let pending_count =
        pending.iter().filter(|trigger| trigger.status == TriggerStatus::Pending).count();
      if pending_count + 1 > MAX_PENDING_TRIGGERS {
        return Err(TriggerCreateError::PendingLimit(format!(
          "session {session_id} has {pending_count} pending triggers (limit {MAX_PENDING_TRIGGERS}); watch several targets with one trigger: --watch A --watch B"
        )));
      }
      for name in login_watch::login_names(&targets) {
        if let Some(existing) = login_watch::watched_trigger_id(&pending, &name) {
          return Err(TriggerCreateError::Verify(format!(
            "session {session_id} already waits on login {name:?} (trigger {existing}); cancel it first"
          )));
        }
      }
    }

    let trigger = PendingTrigger {
      delegate,
      delegate_claimed_at: None,
      id: trigger_id,
      session_id: session_id.to_string(),
      fire_at,
      message: message.to_string(),
      created_at: created_at.unwrap_or_else(UtcDateTime::now),
      status: TriggerStatus::Pending,
      fired_at: None,
      watch_targets: targets,
      fire_reason: None,
      renewed_at: Vec::new(),
    };
    self.save_trigger(&trigger).await.map_err(TriggerCreateError::Failure)?;
    // The boot walk may already have started a trigger file it read after this save; that task
    // fires it.
    self.start_task(trigger.clone(), false);
    tracing::info!(
      target: TRIGGERS_LOG_TARGET,
      trigger_id = %trigger.id,
      session = session_id,
      fire_at = %trigger.fire_at,
      "trigger_created"
    );
    Ok(trigger)
  }

  async fn verify_remote_pids(
    &self,
    targets: &[RemotePid],
    trigger_id: &str,
    max_wait_seconds: i64,
  ) -> Result<(), String> {
    let probes = targets.iter().map(|target| {
      // A pid-only target gets its end recorder inside this verify ssh. A `--cmd` target reads its
      // end from the exit file's mtime instead.
      let recorder = (target.exit_file.is_none() && max_wait_seconds > 0)
        .then_some(RecorderStart { trigger_id, max_wait_seconds });
      let remote = pid_probe_command(target, recorder.as_ref(), None);
      async move { self.ssh_probe_pid(target, trigger_id, SshPurpose::Verify, &remote).await }
    });
    let results = join_all(probes).await;
    let mut bad = Vec::new();
    let target_outcomes = targets.iter().zip(results);
    for (target, outcome) in target_outcomes {
      if outcome.status != ProbeStatus::Alive {
        bad.push(format!(
          "{}:{} -> {} ({})",
          target.host,
          target.pid,
          outcome.status,
          text_repr::str_repr(outcome.raw.trim())
        ));
      }
    }
    if bad.is_empty() {
      Ok(())
    } else {
      Err(format!("verify-on-create failed for remote watch target(s): {}", bad.join("; ")))
    }
  }

  async fn verify_remote_slurm(
    &self,
    targets: &[SlurmJob],
    trigger_id: &str,
  ) -> Result<Map<String, Value>, String> {
    let mut by_host: HashMap<String, Vec<i64>> = HashMap::new();
    for target in targets {
      by_host
        .entry(target.host.clone().expect("remote SLURM targets have hosts"))
        .or_default()
        .push(target.job_id);
    }
    let mut hosts = by_host.keys().cloned().collect::<Vec<_>>();
    hosts.sort();
    let probes = hosts.iter().map(|host| {
      let host = host.clone();
      let mut ids = by_host.get(&host).expect("the host was inserted").clone();
      ids.sort_unstable();
      async move { self.probe_sacct(&ids, trigger_id, Some(&host), SshPurpose::Verify).await }
    });
    let results = join_all(probes).await;
    let mut observed = Map::new();
    let mut bad = Vec::new();
    let host_readings = hosts.iter().zip(results);
    for (host, reading) in host_readings {
      if let Some(error) = &reading.error {
        bad.push(format!("{host} -> {error}"));
        continue;
      }
      let mut ids = by_host.get(host).expect("the host was inserted").clone();
      ids.sort_unstable();
      for job_id in ids {
        let key = slurm_label(Some(host), job_id);
        // A held job is already stuck at registration. Name Slurm's hold reason so the caller
        // learns it now, instead of reading a plain PENDING as a job that will start on its own.
        let state = match reading.states.get(&job_id) {
          Some(row) => {
            let state_key = row.state.split_whitespace().next().unwrap_or_default();
            match reading.held_reason(job_id, state_key) {
              Some(reason) => format!("{} ({reason})", row.state),
              None => row.state.clone(),
            }
          }
          None => "not-yet-registered".to_string(),
        };
        observed.insert(key, Value::String(state));
      }
    }
    if bad.is_empty() {
      Ok(observed)
    } else {
      Err(format!("verify-on-create failed for remote SLURM host(s): {}", bad.join("; ")))
    }
  }

  /// One session's trigger files, in newest-first creation order.
  pub async fn list_triggers(&self, session_id: &str) -> anyhow::Result<Vec<PendingTrigger>> {
    list_session_triggers(&self.features, session_id).await
  }

  /// [`list_unended_session_triggers_sync`] on a blocking thread.
  pub async fn list_unended_triggers(
    &self,
    session_id: &str,
  ) -> anyhow::Result<Vec<PendingTrigger>> {
    let features = Arc::clone(&self.features);
    let session_id = session_id.to_string();
    tokio::task::spawn_blocking(move || list_unended_session_triggers_sync(&features, &session_id))
      .await
      .context("trigger-file list task failed")?
  }

  /// One pending trigger cancelled, with its waiter stopped, and its `--cmd` command ended. Returns
  /// true when this call ended a command or cancelled the trigger. A fired trigger stays as it is
  /// and returns false.
  ///
  /// The trigger is saved cancelled before its command is ended, so a command that cannot be ended
  /// leaves the trigger cancelled and returns a `CommandEndFailed` that names the process. A repeat
  /// cancel of a cancelled trigger ends the timed commands again: it returns true when one is
  /// killed, and false when none is, so a command that has ended is reported as already cancelled.
  pub async fn cancel_trigger(&self, session_id: &str, trigger_id: &str) -> anyhow::Result<bool> {
    if trigger_id.starts_with(trigger_files::IDLE_CHECK_PREFIX) {
      return Ok(false);
    }
    let mut trigger = self.load_trigger(session_id, trigger_id).await?;
    match trigger.status {
      TriggerStatus::Fired => return Ok(false),
      TriggerStatus::Cancelled => {
        let ends = timed_command_ends(&trigger)?;
        return self.end_command_groups(trigger_id, &ends).await;
      }
      TriggerStatus::Pending => {}
    }
    if trigger.delegate_claimed_at.is_some() {
      return Err(ClaimedStart(trigger_id.to_string()).into());
    }
    // Checked before any state change, so a refused cancel leaves the trigger pending.
    let ends = self.command_ends(&trigger).await?;
    match self.cancel_record(&trigger).await? {
      CancelRecord::Cancelled => trigger.status = TriggerStatus::Cancelled,
      CancelRecord::Claimed => return Err(ClaimedStart(trigger_id.to_string()).into()),
      CancelRecord::NotPending => return Ok(false),
    }
    self.github.forget(trigger_id);
    if let Some(task) =
      self.tasks.lock().expect("trigger task map is not poisoned").remove(trigger_id)
    {
      task.abort();
    }
    tracing::info!(target: TRIGGERS_LOG_TARGET, trigger_id, session = session_id, "trigger_cancelled");
    self.end_command_groups(trigger_id, &ends).await?;
    Ok(true)
  }

  /// The restart of every pending trigger found under the configured sessions directory.
  ///
  /// One blocking walk reads every session's trigger files in parallel, and the pending triggers
  /// then start in directory order. A trigger task writes only its own file, so reading every file
  /// before the first start reads what the walk would read with the starts in between. The boot
  /// step runs this walk after the port opens, so a trigger that a live create registered first is
  /// skipped here rather than started twice.
  pub async fn recover_pending(self: &Arc<Self>) -> anyhow::Result<()> {
    let stop = self.features.services.startup_stop.clone();
    let sessions_dir = self.features.store.config().sessions_dir();
    let home = self.features.store.config().charliebot_home.clone();
    // A file this index proves not pending needs no read. Its row is served only while the file
    // keeps the identity the row recorded, and a file whose status changed was rewritten since.
    let _walk_timer = SlowBootStep::start("trigger_walk");
    let index = TriggerIndex::read(&home);
    let walk_stop = stop.clone();
    let store = Arc::clone(&self.features.store);
    let walk = tokio::task::spawn_blocking(move || {
      io_ledger::measured("trigger_walk", || {
        read_session_triggers(&sessions_dir, &walk_stop, &index, &store)
      })
    })
    .await
    .context("trigger recovery walk task failed")?;
    for session in walk.sessions {
      let mut recovered = 0u64;
      for (path, loaded) in session.triggers {
        if stop.is_cancelled() {
          return Ok(());
        }
        let trigger = match loaded {
          Ok(trigger) => trigger,
          Err(error) => {
            self.report_unreadable_trigger(&session.dir, &path, &error).await;
            continue;
          }
        };
        if trigger.status == TriggerStatus::Pending && self.start_task(trigger.clone(), true) {
          recovered += 1;
          tracing::info!(
            target: TRIGGERS_LOG_TARGET,
            trigger_id = %trigger.id,
            session = %trigger.session_id,
            "trigger_recovered"
          );
        }
      }
      log_slow_trigger_recovery(&session.dir, recovered, session.read_time);
    }
    walk.end?;
    tracing::info!(
      target: TRIGGERS_LOG_TARGET,
      held_sessions = self.features.store.foreign_session_count(),
      "boot_foreign_sessions"
    );
    // The rows this boot proved: the files it read as not pending, and the files the index served.
    // The write keeps the next boot's walk to the files that are pending or new.
    if let Err(error) = trigger_index::write(&home, &walk.index_rows) {
      tracing::warn!(target: TRIGGERS_LOG_TARGET, error = %error, "trigger_index_write_failed");
    }
    Ok(())
  }

  /// Logs a trigger file the boot walk cannot read, and wakes its open session if the file may hold a wait. The input
  /// id names the trigger, so later starts add nothing. The file stays for a release that can read it.
  async fn report_unreadable_trigger(
    &self,
    session_dir: &Path,
    path: &Path,
    error: &anyhow::Error,
  ) {
    let reason = format!("{error:#}");
    tracing::error!(
      target: TRIGGERS_LOG_TARGET,
      path = %path.display(),
      error = %reason,
      "trigger_recovery_load_failed"
    );
    // A file removed since the walk listed it holds no wait.
    if is_not_found(error) {
      return;
    }
    let session_id = session_dir.file_name().unwrap_or_default().to_string_lossy();
    let stored = std::fs::read(path)
      .ok()
      .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
      .unwrap_or_default();
    // A fired or cancelled trigger is no wait, whatever else of its file does not read.
    if matches!(
      TriggerStatus::deserialize(&stored["status"]),
      Ok(TriggerStatus::Fired | TriggerStatus::Cancelled)
    ) {
      return;
    }
    let trigger_id = stored["id"]
      .as_str()
      .map(str::to_string)
      .unwrap_or_else(|| path.file_stem().unwrap_or_default().to_string_lossy().into_owned());
    let message = format!(
      "Trigger {trigger_id} of this session could not be read at the server start: {reason}. Nobody watches this wait until a release that can read it starts. Its file is left in place."
    );
    let sent: anyhow::Result<()> = async {
      if self.dormancy_reason(&session_id).await?.is_none() {
        self.admit_wake(&session_id, &format!("trigger-unreadable:{trigger_id}"), &message).await?;
      }
      Ok(())
    }
    .await;
    if let Err(error) = sent {
      tracing::error!(
        target: TRIGGERS_LOG_TARGET,
        trigger_id,
        session = %session_id,
        error = %format!("{error:#}"),
        "trigger_unreadable_unreported"
      );
    }
  }

  /// Starts the trigger's waiter unless a waiter for the same trigger is already registered, and
  /// returns whether it started one. The check and the insert share the map's lock, so a live
  /// create and the boot walk cannot both start the same trigger: whichever registers first fires
  /// it.
  fn start_task(self: &Arc<Self>, trigger: PendingTrigger, recovered: bool) -> bool {
    let id = trigger.id.clone();
    let mut tasks = self.tasks.lock().expect("trigger task map is not poisoned");
    if tasks.contains_key(&id) {
      return false;
    }
    let manager = Arc::clone(self);
    let task_id = id.clone();
    let handle = tokio::spawn(async move {
      manager.wait_and_fire_with_retry(trigger, recovered).await;
      manager.tasks.lock().expect("trigger task map is not poisoned").remove(&id);
    });
    tasks.insert(task_id, handle);
    true
  }

  async fn dormancy_reason(&self, session_id: &str) -> anyhow::Result<Option<String>> {
    if self.features.store.load_meta(session_id).await?.is_none() {
      return Ok(None);
    }
    if self.features.store.task_state(session_id)? != "open" {
      return Ok(Some("target task is archived".to_string()));
    }
    Ok(None)
  }

  fn trigger_path(&self, session_id: &str, trigger_id: &str) -> PathBuf {
    trigger_files::trigger_path(&self.features.store.session_dir(session_id), trigger_id)
  }

  async fn load_trigger(
    &self,
    session_id: &str,
    trigger_id: &str,
  ) -> anyhow::Result<PendingTrigger> {
    self.load_trigger_path(&self.trigger_path(session_id, trigger_id)).await
  }

  async fn load_trigger_path(&self, path: &Path) -> anyhow::Result<PendingTrigger> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || trigger_files::read_trigger(&path))
      .await
      .expect("trigger read task completes")
  }

  async fn save_trigger(&self, trigger: &PendingTrigger) -> anyhow::Result<()> {
    let session_dir = self.features.store.session_dir(&trigger.session_id);
    let trigger = trigger.clone();
    let renewal = self.renewal.clone();
    tokio::task::spawn_blocking(move || renewal.write_trigger(&session_dir, &trigger))
      .await
      .expect("trigger publish task completes")
  }

  async fn cancel_record(&self, trigger: &PendingTrigger) -> anyhow::Result<CancelRecord> {
    let path = self.trigger_path(&trigger.session_id, &trigger.id);
    let session_dir = self.features.store.session_dir(&trigger.session_id);
    let renewal = self.renewal.clone();
    tokio::task::spawn_blocking(move || renewal.cancel_unclaimed(&path, &session_dir))
      .await
      .context("trigger cancel task failed")?
  }

  async fn reload_pending(
    &self,
    trigger: &PendingTrigger,
  ) -> anyhow::Result<Option<PendingTrigger>> {
    let path = self.trigger_path(&trigger.session_id, &trigger.id);
    let fresh = match self.load_trigger_path(&path).await {
      Ok(fresh) => fresh,
      Err(error) if is_not_found(&error) => {
        tracing::warn!(target: TRIGGERS_LOG_TARGET, trigger_id = %trigger.id, "trigger_file_missing_after_sleep");
        return Ok(None);
      }
      Err(error) => return Err(error),
    };
    Ok((fresh.status == TriggerStatus::Pending).then_some(fresh))
  }

  async fn cancel_undeliverable(
    &self,
    trigger: &mut PendingTrigger,
    reason: String,
  ) -> anyhow::Result<()> {
    trigger.status = TriggerStatus::Cancelled;
    trigger.fire_reason = Some(reason.clone());
    self.save_trigger(trigger).await?;
    self.tasks.lock().expect("trigger task map is not poisoned").remove(&trigger.id);
    tracing::info!(
      target: TRIGGERS_LOG_TARGET,
      trigger_id = %trigger.id,
      session = %trigger.session_id,
      reason,
      "trigger_cancelled_archived_session"
    );
    // The trigger is saved cancelled before its command is ended, so a command that cannot be
    // verified still leaves the trigger cancelled, and the error is returned to the caller that
    // logs it.
    let ends = self.command_ends(trigger).await?;
    self.end_command_groups(&trigger.id, &ends).await?;
    Ok(())
  }

  async fn fire_task_tree(
    &self,
    trigger: &mut PendingTrigger,
    message: &str,
  ) -> anyhow::Result<()> {
    if !self.admit_wake(&trigger.session_id, &trigger.id, message).await? {
      self.cancel_undeliverable(trigger, "target task is archived".to_string()).await?;
      return Ok(());
    }
    tracing::info!(
      target: TRIGGERS_LOG_TARGET,
      trigger_id = %trigger.id,
      session = %trigger.session_id,
      "trigger_delivered_to_task_tree"
    );
    Ok(())
  }

  /// Admits one scheduled-trigger input to `session_id` and starts it. A second call with the same
  /// `input_id` adds nothing. Answers false for an archived target.
  pub async fn admit_wake(
    &self,
    session_id: &str,
    input_id: &str,
    message: &str,
  ) -> anyhow::Result<bool> {
    self.features.store.load_task_meta(session_id).await?;
    let fields = json!({ (event_types::INPUT_ID): input_id });
    match self
      .dispatcher
      .admit_input(session_id, event_types::SCHEDULED_TRIGGER, message, ACTOR_SYSTEM, fields)
      .await
    {
      Ok(_) => {}
      Err(StoreError::Archived(_)) => {
        tracing::info!(
          target: TRIGGERS_LOG_TARGET,
          trigger_id = %input_id,
          session = %session_id,
          "trigger_cancelled_archived_target"
        );
        return Ok(false);
      }
      Err(error) => return Err(error.into()),
    }
    self.dispatcher.dispatch_pending(session_id).await?;
    Ok(true)
  }

  async fn stamp_fired(
    &self,
    trigger: &mut PendingTrigger,
    reason: WaitReason,
    fire_log: Option<FireLog>,
  ) -> anyhow::Result<()> {
    trigger.status = TriggerStatus::Fired;
    trigger.fired_at = Some(UtcDateTime::now());
    trigger.fire_reason = Some(reason.to_string());
    self.save_trigger(trigger).await?;
    self.tasks.lock().expect("trigger task map is not poisoned").remove(&trigger.id);
    match fire_log {
      None => tracing::info!(
        target: TRIGGERS_LOG_TARGET,
        trigger_id = %trigger.id,
        session = %trigger.session_id,
        reason = %reason,
        "trigger_fired"
      ),
      Some(log) => log_remote_fired(trigger, reason, &log),
    }
    Ok(())
  }
}

impl PendingTriggerCancel for TriggerManager {
  fn cancel_pending<'a>(
    &'a self,
    session_id: &'a str,
  ) -> BoxFuture<'a, PendingTriggerCancelOutcome> {
    Box::pin(async move {
      let mut outcome = PendingTriggerCancelOutcome::default();
      let triggers = match self.list_triggers(session_id).await {
        Ok(triggers) => triggers,
        Err(error) => {
          outcome.failures.push(format!(
            "the pending triggers of session {session_id} could not be listed: {error:#}"
          ));
          return outcome;
        }
      };
      // Every pending trigger is attempted: one whose command cannot be ended does not keep the
      // others pending.
      for trigger in triggers {
        if trigger.status != TriggerStatus::Pending {
          continue;
        }
        match self.cancel_trigger(session_id, &trigger.id).await {
          Ok(true) => outcome.cancelled.push(trigger.id),
          Ok(false) => {}
          Err(error) => {
            // A trigger whose command could not be ended is cancelled, so it is listed as cancelled
            // and as a failure.
            if error.is::<CommandEndFailed>() {
              outcome.cancelled.push(trigger.id.clone());
            }
            outcome.failures.push(pending_cancel_failure(&trigger.id, error));
          }
        }
      }
      outcome
    })
  }
}

/// The line that a worker's close reports for a trigger whose cancel failed: the refusal of a
/// command that cannot be verified, the statement of a command that could not be ended, or the
/// error.
fn pending_cancel_failure(trigger_id: &str, error: anyhow::Error) -> String {
  match error.downcast::<CommandUnverified>() {
    Ok(unverified) => unverified.refusal(),
    Err(error) => match error.downcast::<CommandEndFailed>() {
      Ok(failed) => failed.statement().to_string(),
      Err(error) => format!("trigger {trigger_id} could not be cancelled: {error:#}"),
    },
  }
}

fn deadline_after(delay_seconds: i64) -> anyhow::Result<UtcDateTime> {
  let duration = time::Duration::seconds(delay_seconds);
  let deadline = UtcDateTime::now()
    .into_inner()
    .checked_add(duration)
    .ok_or_else(|| anyhow!("delay_seconds is out of range"))?;
  UtcDateTime::parse(&deadline.format(&Rfc3339)?).context("format trigger deadline")
}

#[cfg(test)]
#[path = "triggers_tests.rs"]
mod tests;
