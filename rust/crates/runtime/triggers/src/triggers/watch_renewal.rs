//! Watch renewal: the wait that lets a watch outlast the pure-delay limit.
//!
//! A registration with watch targets may ask for a wait of up to `MAX_WATCH_WAIT_SECONDS` (`wait_limits.rs`). The
//! server waits for such a watch in legs of at most one check interval, which is `MAX_TRIGGER_DELAY_SECONDS` in production. A leg that runs out
//! with targets still alive, before the trigger's own deadline, asks each target afresh whether it lives. When every
//! target answers, the watch is renewed: the trigger file gains a `renewed_at` entry, the log gains `trigger_renewed`,
//! no input is admitted, and the next leg watches the targets still alive. A target that does not answer ends the wait
//! as a timeout.
//!
//! The module extends `TriggerManager` with the leg loop and its liveness check. The parent reaches it through the
//! method `wait_with_renewals` alone, and the definitions both share live in the leaf modules beside it.

use anyhow::Context;
use charliebot_core::logging::TRIGGERS_LOG_TARGET;
use charliebot_store::metadata::UtcDateTime;
use charliebot_store::trigger_files::{PendingTrigger, WatchTarget};
use futures_util::future::join_all;

use super::model::{LegOutcome, ProbeStatus, SshPurpose, TriggerManager, WaitOutcome, WaitReason};
use super::probe::pid_probe_command;
use super::target_labels::{alive_label, probe_error_note};
use super::watch_targets::{remote_pid, slurm_job};

/// What a liveness check found: the still-alive label of each checked target, and whether every target answered.
pub(super) struct LivenessCheck {
  pub(super) labels: Vec<String>,
  pub(super) all_answered: bool,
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
  pub(super) async fn wait_with_renewals(
    &self,
    trigger: &PendingTrigger,
  ) -> anyhow::Result<WaitOutcome> {
    let mut leg = trigger.clone();
    let mut last_check = trigger.renewed_at.last().copied().unwrap_or(trigger.created_at);
    let mut finished = Vec::new();
    let mut remote_ends = Vec::new();
    let mut watch_failed = false;
    loop {
      leg.fire_at = self.check_after(last_check).min(trigger.fire_at);
      let LegOutcome { mut outcome, renewable, watch_failed: leg_failed } =
        self.wait_one_leg(&leg).await?;
      for label in std::mem::take(&mut outcome.finished) {
        if !finished.contains(&label) {
          finished.push(label);
        }
      }
      remote_ends.append(&mut outcome.remote_ends);
      watch_failed |= leg_failed;
      // A leg renews only when it ran out with every still-alive target one the next leg can watch. A group that
      // gave up on an unreachable host, or that has no probe program, reports none, and its wake fires as it did.
      let kept = renewable.iter().map(alive_label).collect::<Vec<_>>();
      let may_renew = outcome.reason == WaitReason::Timeout
        && leg.fire_at < trigger.fire_at
        && !renewable.is_empty()
        && outcome.still_alive.iter().all(|label| kept.contains(label));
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

  /// One renewal stamped in a trigger's file and logged. The stamp runs on one blocking thread, so a dropped waiter
  /// leaves a whole file. Returns the stamped time, or `None` for a trigger that is no longer pending.
  async fn record_renewal(
    &self,
    trigger: &PendingTrigger,
    still_alive: &[String],
  ) -> anyhow::Result<Option<UtcDateTime>> {
    let path = self.trigger_path(&trigger.session_id, &trigger.id);
    let session_dir = self.features.store.session_dir(&trigger.session_id);
    let renewal = self.renewal.clone();
    let renewed_at = UtcDateTime::now();
    let renewals =
      tokio::task::spawn_blocking(move || renewal.stamp_renewal(&path, &session_dir, renewed_at))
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
  pub(super) async fn check_liveness(
    &self,
    targets: &[WatchTarget],
    trigger_id: &str,
  ) -> LivenessCheck {
    let remote_pids = targets.iter().filter_map(remote_pid).collect::<Vec<_>>();
    let pid_probes = remote_pids.iter().map(|target| {
      // The check reads no end file: the wait's own DEAD probe reads and deletes it.
      let remote = pid_probe_command(target, None, None);
      async move { self.ssh_probe_pid(target, trigger_id, SshPurpose::Check, &remote).await }
    });
    let mut slurm_hosts: Vec<(Option<String>, Vec<i64>)> = Vec::new();
    let slurm_jobs = targets.iter().filter_map(slurm_job);
    for job in slurm_jobs {
      match slurm_hosts.iter_mut().find(|(host, _)| host == &job.host) {
        Some((_, ids)) => ids.push(job.job_id),
        None => slurm_hosts.push((job.host, vec![job.job_id])),
      }
    }
    let slurm_probes = slurm_hosts
      .iter()
      .map(|(host, ids)| self.probe_sacct(ids, trigger_id, host.as_deref(), SshPurpose::Check));
    let (pid_outcomes, slurm_readings) = tokio::join!(join_all(pid_probes), join_all(slurm_probes));
    let mut pid_outcomes = pid_outcomes.into_iter();
    let mut check = LivenessCheck { labels: Vec::new(), all_answered: true };
    for target in targets {
      let label = alive_label(target);
      let error = match target {
        WatchTarget::LocalPid { .. }
        | WatchTarget::Login { .. }
        // A failed read is no result, so a GitHub watch never ends a wait by not answering.
        | WatchTarget::GithubTests { .. } => None,
        WatchTarget::RemotePid { .. } => {
          let outcome = pid_outcomes.next().expect("each remote pid was probed");
          (outcome.status == ProbeStatus::Error).then_some(outcome.raw)
        }
        WatchTarget::SlurmJob { host, .. } => {
          let index = slurm_hosts
            .iter()
            .position(|(probed, _)| probed == host)
            .expect("each Slurm host was probed");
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
    last_check
      .into_inner()
      .checked_add(self.renewal.check_interval)
      .map_or(last_check, UtcDateTime::from)
  }
}
