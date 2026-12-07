//! Long watches: the wait limit of a registration, and the renewal that lets a watch outlast the pure-delay limit.
//!
//! A registration with watch targets may ask for a wait of up to `MAX_WATCH_WAIT_SECONDS`. The server waits for such a
//! watch in legs of at most one check interval, which is `MAX_TRIGGER_DELAY_SECONDS` in production. A leg that runs out
//! with targets still alive, before the trigger's own deadline, asks each target afresh whether it lives. When every
//! target answers, the watch is renewed: the trigger file gains a `renewed_at` entry, the log gains `trigger_renewed`,
//! no input is admitted, and the next leg watches the targets still alive. A target that does not answer ends the wait
//! as a timeout.

use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex as StdMutex};

use anyhow::Context;
use charliebot_core::logging::TRIGGERS_LOG_TARGET;
use charliebot_store::metadata::UtcDateTime;
use charliebot_store::trigger_files::{self, PendingTrigger, TriggerStatus, WatchTarget};
use futures_util::future::join_all;

use super::{
  MAX_TRIGGER_DELAY_SECONDS, ProbeStatus, SshPurpose, TriggerManager, WaitOutcome, WaitReason, pid_probe_command,
  remote_pid, slurm_job, slurm_label, still_alive_label,
};

/// The longest wait, in seconds, that a registration with watch targets accepts: seven days.
///
/// A watch may outlast [`MAX_TRIGGER_DELAY_SECONDS`] because the server checks it at that interval. A check that
/// finds every unfinished target answering renews the watch: it stamps `renewed_at` in the trigger file, logs
/// `trigger_renewed`, and admits no input. A check that a target does not answer wakes the session as a timeout.
/// Seven days covers a job at the usual longest Slurm time limit, and it bounds how long a forgotten watch holds one
/// of the session's `MAX_PENDING_TRIGGERS` slots.
pub const MAX_WATCH_WAIT_SECONDS: i64 = 604_800;

/// The longest wait a registration accepts, by whether it names watch targets. The schedule route and the
/// `session trigger` command both ask here, so neither spells the rule on its own.
pub fn max_delay_seconds(watched: bool) -> i64 {
  if watched { MAX_WATCH_WAIT_SECONDS } else { MAX_TRIGGER_DELAY_SECONDS }
}

/// The refusal detail of a registration that asks for a longer wait than its kind accepts, or `None` within the limit.
pub(super) fn delay_refusal(delay_seconds: i64, watched: bool) -> Option<String> {
  let limit = max_delay_seconds(watched);
  let kind = if watched { "a trigger with watch targets" } else { "a trigger without watch targets" };
  (delay_seconds > limit).then(|| format!("delay_seconds {delay_seconds} exceeds the {limit} second limit of {kind}"))
}

/// The renewal state of one trigger manager.
#[derive(Clone)]
pub(super) struct RenewalState {
  /// The longest a watch waits between liveness checks.
  pub(super) check_interval: time::Duration,
  /// Held by every trigger-file write. A renewal reads and rewrites its file under it, so a renewal never puts a
  /// cancelled trigger back to pending.
  record_lock: Arc<StdMutex<()>>,
}

impl RenewalState {
  pub(super) fn new() -> Self {
    Self {
      check_interval: time::Duration::seconds(MAX_TRIGGER_DELAY_SECONDS),
      record_lock: Arc::new(StdMutex::new(())),
    }
  }

  /// One trigger file written under the record lock. It blocks, so the caller runs it on a blocking thread.
  pub(super) fn write_trigger(&self, session_dir: &Path, trigger: &PendingTrigger) -> anyhow::Result<()> {
    let _guard = self.record_lock.lock().expect("trigger record lock is not poisoned");
    trigger_files::write_trigger(session_dir, trigger)
  }
}

/// One leg's outcome, with the targets a renewal would keep watching and whether a `--cmd` target that settled in
/// the leg failed its watch.
pub(super) struct LegOutcome {
  pub(super) outcome: WaitOutcome,
  pub(super) renewable: Vec<WatchTarget>,
  pub(super) watch_failed: bool,
}

/// What a liveness check found: the still-alive label of each checked target, and whether every target answered.
pub(super) struct LivenessCheck {
  pub(super) labels: Vec<String>,
  pub(super) all_answered: bool,
}

/// The one-line note a wake carries for a probe error: its first line, cut at 120 characters.
pub(super) fn probe_error_note(error: &str) -> String {
  error.lines().next().unwrap_or_default().chars().take(120).collect()
}

/// Whether a trigger-file read failed because the file is gone.
pub(super) fn is_not_found(error: &anyhow::Error) -> bool {
  error.downcast_ref::<io::Error>().is_some_and(|io_error| io_error.kind() == io::ErrorKind::NotFound)
}

/// The label a wake gives one target that is still alive when its wait runs out.
pub(super) fn alive_label(target: &WatchTarget) -> String {
  match target {
    WatchTarget::LocalPid { pid, log, .. } => still_alive_label(&pid.to_string(), log.as_deref()),
    WatchTarget::RemotePid { host, pid, log, .. } => still_alive_label(&format!("{host}:{pid}"), log.as_deref()),
    WatchTarget::SlurmJob { host, job_id } => slurm_label(host.as_deref(), *job_id),
  }
}

/// The Slurm jobs of one host that are still alive when their wait runs out, as the targets a renewed leg watches.
pub(super) fn slurm_targets(host: Option<&str>, job_ids: &[i64]) -> Vec<WatchTarget> {
  job_ids.iter().map(|job_id| WatchTarget::SlurmJob { host: host.map(str::to_string), job_id: *job_id }).collect()
}

impl TriggerManager {
  /// The whole wait of a watch. It waits in legs of at most the check interval: a leg that ends with targets still
  /// alive, before the trigger's own deadline, runs the liveness check, and when every target answers, the watch is
  /// renewed and the next leg waits for the targets still alive. The wait ends when the targets finish, a job is held,
  /// a target does not answer its check, or the deadline comes.
  ///
  /// The check times follow the trigger file: each is one interval after the last `renewed_at` entry, or after the
  /// creation. A restarted server therefore resumes the same schedule, and a check that came due while it was down
  /// runs at once.
  pub(super) async fn wait_with_renewals(&self, trigger: &PendingTrigger) -> anyhow::Result<WaitOutcome> {
    let mut leg = trigger.clone();
    let mut last_check = trigger.renewed_at.last().copied().unwrap_or(trigger.created_at);
    let mut finished = Vec::new();
    let mut remote_ends = Vec::new();
    let mut watch_failed = false;
    loop {
      leg.fire_at = self.check_after(last_check).min(trigger.fire_at);
      let LegOutcome { mut outcome, renewable, watch_failed: leg_failed } = self.wait_one_leg(&leg).await?;
      finished.append(&mut outcome.finished);
      remote_ends.append(&mut outcome.remote_ends);
      watch_failed |= leg_failed;
      // A leg renews only when it ran out with every still-alive target one the next leg can watch. A group that
      // gave up on an unreachable host, or that has no probe program, reports none, and its wake fires as it did.
      let may_renew = outcome.reason == WaitReason::Timeout
        && leg.fire_at < trigger.fire_at
        && !renewable.is_empty()
        && renewable.len() == outcome.still_alive.len();
      if may_renew {
        let check = self.check_liveness(&renewable, &trigger.id).await;
        outcome.still_alive = check.labels;
        if check.all_answered
          && let Some(renewed_at) = self.record_renewal(trigger, &outcome.still_alive).await?
        {
          last_check = renewed_at;
          leg.watch_targets = renewable;
          continue;
        }
      }
      if outcome.reason == WaitReason::Completed && watch_failed {
        outcome.reason = WaitReason::WatchFailed;
      }
      outcome.finished = finished;
      outcome.remote_ends = remote_ends;
      return Ok(outcome);
    }
  }

  /// One renewal stamped in a trigger's file: the read, the pending check and the write run under the record lock on
  /// one blocking thread, so a cancel that lands first stays cancelled and a dropped waiter leaves a whole file.
  /// Returns the stamped time, or `None` for a trigger that is no longer pending.
  async fn record_renewal(
    &self,
    trigger: &PendingTrigger,
    still_alive: &[String],
  ) -> anyhow::Result<Option<UtcDateTime>> {
    let path = self.trigger_path(&trigger.session_id, &trigger.id);
    let session_dir = self.features.store.session_dir(&trigger.session_id);
    let record_lock = Arc::clone(&self.renewal.record_lock);
    let renewed_at = UtcDateTime::now();
    let renewals = tokio::task::spawn_blocking(move || -> anyhow::Result<Option<usize>> {
      let _guard = record_lock.lock().expect("trigger record lock is not poisoned");
      let mut stored = match trigger_files::read_trigger(&path) {
        Ok(stored) => stored,
        Err(error) if is_not_found(&error) => return Ok(None),
        Err(error) => return Err(error),
      };
      if stored.status != TriggerStatus::Pending {
        return Ok(None);
      }
      stored.renewed_at.push(renewed_at);
      trigger_files::write_trigger(&session_dir, &stored)?;
      Ok(Some(stored.renewed_at.len()))
    })
    .await
    .context("trigger renewal task failed")??;
    let Some(renewals) = renewals else { return Ok(None) };
    tracing::info!(
      target: TRIGGERS_LOG_TARGET,
      trigger_id = %trigger.id,
      session = %trigger.session_id,
      renewals,
      fire_at = %trigger.fire_at,
      still_alive = %still_alive.join(", "),
      "trigger_renewed"
    );
    Ok(Some(renewed_at))
  }

  /// The liveness check of a watch's unfinished targets, each asked afresh: a remote pid by one `kill -0` ssh, and
  /// a Slurm job by one sacct query per host. A local pid needs no question, because its pidfd reports the exit
  /// itself. A probe that finds a target finished counts as an answer, and the renewed wait then settles that
  /// target. The labels are the wake's still-alive labels, and a target that did not answer carries the probe error.
  pub(super) async fn check_liveness(&self, targets: &[WatchTarget], trigger_id: &str) -> LivenessCheck {
    let remote_pids = targets.iter().filter_map(remote_pid).collect::<Vec<_>>();
    let pid_probes = remote_pids.iter().map(|target| {
      // The check reads no end file: the wait's own DEAD probe reads and deletes it.
      let remote = pid_probe_command(target, None, None);
      async move { self.ssh_probe_pid(target, trigger_id, SshPurpose::Check, &remote).await }
    });
    let mut slurm_hosts: Vec<(Option<String>, Vec<i64>)> = Vec::new();
    for job in targets.iter().filter_map(slurm_job) {
      match slurm_hosts.iter_mut().find(|(host, _)| host == &job.host) {
        Some((_, ids)) => ids.push(job.job_id),
        None => slurm_hosts.push((job.host, vec![job.job_id])),
      }
    }
    let slurm_probes =
      slurm_hosts.iter().map(|(host, ids)| self.probe_sacct(ids, trigger_id, host.as_deref(), SshPurpose::Check));
    let (pid_outcomes, slurm_readings) = tokio::join!(join_all(pid_probes), join_all(slurm_probes));
    let mut pid_outcomes = pid_outcomes.into_iter();
    let mut check = LivenessCheck { labels: Vec::new(), all_answered: true };
    for target in targets {
      let label = alive_label(target);
      let error = match target {
        WatchTarget::LocalPid { .. } => None,
        WatchTarget::RemotePid { .. } => {
          let outcome = pid_outcomes.next().expect("each remote pid was probed");
          (outcome.status == ProbeStatus::Error).then_some(outcome.raw)
        }
        WatchTarget::SlurmJob { host, .. } => {
          let index = slurm_hosts.iter().position(|(probed, _)| probed == host).expect("each Slurm host was probed");
          slurm_readings[index].error.clone()
        }
      };
      match error {
        None => check.labels.push(label),
        Some(error) => {
          check.all_answered = false;
          check.labels.push(format!("{label} (unreachable: {})", probe_error_note(&error)));
        }
      }
    }
    check
  }

  /// The next liveness check after the last one. The first follows the trigger's creation.
  fn check_after(&self, last_check: UtcDateTime) -> UtcDateTime {
    last_check.into_inner().checked_add(self.renewal.check_interval).map_or(last_check, UtcDateTime::from)
  }
}
