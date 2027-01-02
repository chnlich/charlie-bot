//! The wait loops that hold a pending trigger until its watched target ends or its delay passes.

use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::Context;
use charliebot_core::logging::TRIGGERS_LOG_TARGET;
use charliebot_core::proc_identity::is_process_gone;
use charliebot_core::turn_labels;
use charliebot_store::metadata::UtcDateTime;
use charliebot_store::trigger_files::{PendingTrigger, WatchTarget};
use futures_util::future::join_all;
use futures_util::stream::{FuturesUnordered, StreamExt};
use time::OffsetDateTime;
use tokio::io::Interest;
use tokio::io::unix::AsyncFd;
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep, sleep_until};

use super::fire_log::{build_fire_log, end_reading_or_warn, format_suffix, seen_gone_only};
use super::model::{
  LegOutcome, LocalPid, ProbeStatus, RemotePid, SLURM_ACTIVE_STATES, SacctReading, SlurmJob,
  SshPurpose, TriggerManager, WaitGroup, WaitGroupOutcome, WaitOutcome, WaitReason,
  remaining_until,
};
use super::probe::{open_pidfd, pid_probe_command, program_available, unsettled_target_labels};
use super::target_labels::{alive_label, probe_error_note, slurm_label};
use super::watch_targets::{has_remote_target, wait_groups};
use crate::end_record::{self, EndSource, RemoteTargetEnd, SLURM_TERMINAL_STATES};
use crate::held_session::{HeldEnd, HeldTarget};

impl TriggerManager {
  /// One trigger's whole wait. A pure delay sleeps to its deadline, and a watch waits in renewed legs.
  pub(super) async fn wait_for_trigger(
    &self,
    trigger: &PendingTrigger,
  ) -> anyhow::Result<WaitOutcome> {
    if trigger.watch_targets.is_empty() {
      sleep(remaining_until(trigger.fire_at)).await;
      return Ok(WaitOutcome {
        reason: WaitReason::Timeout,
        finished: Vec::new(),
        held: Vec::new(),
        still_alive: Vec::new(),
        remote_ends: Vec::new(),
      });
    }
    self.wait_with_renewals(trigger).await
  }

  /// One leg of a watch: every wait group runs until `trigger.fire_at`, which is the leg's end.
  pub(super) async fn wait_one_leg(&self, trigger: &PendingTrigger) -> anyhow::Result<LegOutcome> {
    let groups = wait_groups(&trigger.watch_targets);
    // A held job ends the wait on its own: it never starts without an operator, so the wake must not wait for the
    // other groups. The groups run unordered, and the first group that reports a hold abandons the rest.
    let mut waits = FuturesUnordered::new();
    for group in groups {
      waits.push(async move {
        match group {
          WaitGroup::Local(targets) => self.wait_with_pidfd(trigger, &targets).await,
          WaitGroup::Remote(targets) => self.wait_with_remote_probe(trigger, &targets).await,
          WaitGroup::Slurm(targets) => self.wait_with_sacct(trigger, &targets).await,
          WaitGroup::Login(targets) => self.wait_with_login(trigger, &targets).await,
          WaitGroup::GithubTests(targets) => self.wait_with_github(trigger, &targets).await,
        }
      });
    }
    let mut finished = Vec::new();
    let mut still_alive = Vec::new();
    let mut held = Vec::new();
    let mut remote_ends = Vec::new();
    let mut renewable = Vec::new();
    let mut watch_failed = false;
    while let Some(result) = waits.next().await {
      let group = result?;
      finished.extend(group.finished);
      still_alive.extend(group.still_alive);
      held.extend(group.held);
      remote_ends.extend(group.remote_ends);
      renewable.extend(group.renewable);
      watch_failed |= group.watch_failed;
      if !held.is_empty() {
        for label in unsettled_target_labels(&trigger.watch_targets, &finished, &held) {
          if !still_alive.contains(&label) {
            still_alive.push(label);
          }
        }
        let outcome =
          WaitOutcome { reason: WaitReason::Held, finished, held, still_alive, remote_ends };
        return Ok(LegOutcome { outcome, renewable: Vec::new(), watch_failed });
      }
    }
    let reason = match (still_alive.is_empty(), watch_failed) {
      (false, _) => WaitReason::Timeout,
      (true, true) => WaitReason::WatchFailed,
      (true, false) => WaitReason::Completed,
    };
    let outcome = WaitOutcome { reason, finished, held, still_alive, remote_ends };
    Ok(LegOutcome { outcome, renewable, watch_failed })
  }

  pub(super) async fn watch_dormancy(&self, session_id: &str) -> anyhow::Result<String> {
    loop {
      sleep(self.timing.dormancy_interval).await;
      if let Some(reason) = self.dormancy_reason(session_id).await? {
        return Ok(reason);
      }
    }
  }

  pub(super) async fn wait_and_fire(
    self: &Arc<Self>,
    trigger: PendingTrigger,
    recovered: bool,
  ) -> anyhow::Result<()> {
    if trigger.id.starts_with(charliebot_store::trigger_files::IDLE_CHECK_PREFIX) {
      return self.wait_for_idle(trigger).await;
    }
    // A claimed delegate start is finished without a second wait: its command has ended.
    if trigger.delegate_claimed_at.is_some() {
      let Some(mut claimed) = self.reload_pending(&trigger).await? else { return Ok(()) };
      return self.start_claimed_delegate(&mut claimed, None).await;
    }
    let outcome = tokio::select! {
      biased;
      dormant = self.watch_dormancy(&trigger.session_id) => {
        let fresh = self.reload_pending(&trigger).await?;
        let Some(mut fresh) = fresh else { return Ok(()) };
        self.cancel_undeliverable(&mut fresh, dormant?).await?;
        return Ok(());
      }
      outcome = self.wait_for_trigger(&trigger) => outcome?,
    };
    // The wake moment, taken before the fire path runs, so lag_ms and wait_s measure the wait and not the dispatch.
    let fired_at = UtcDateTime::now();
    let Some(mut fresh) = self.reload_pending(&trigger).await? else { return Ok(()) };
    let mut message = if fresh.watch_targets.is_empty() {
      format!("{}] {}", turn_labels::TRIGGER_FIRED, fresh.message)
    } else {
      format!(
        "{} | {}] {}{}",
        turn_labels::TRIGGER_FIRED,
        outcome.reason,
        fresh.message,
        format_suffix(outcome.reason, &outcome.finished, &outcome.held, &outcome.still_alive)
      )
    };
    self.github.append_details(&fresh, &mut message);
    if self.features.store.load_meta(&fresh.session_id).await?.is_none() {
      self.cancel_undeliverable(&mut fresh, "metadata_unavailable".to_string()).await?;
      return Ok(());
    }
    if let Some(reason) = self.dormancy_reason(&fresh.session_id).await? {
      self.cancel_undeliverable(&mut fresh, reason).await?;
      return Ok(());
    }
    if fresh.delegate.is_some() {
      if outcome.reason == WaitReason::Completed {
        let path = self.trigger_path(&fresh.session_id, &fresh.id);
        let session_dir = self.features.store.session_dir(&fresh.session_id);
        let renewal = self.renewal.clone();
        let claimed =
          tokio::task::spawn_blocking(move || renewal.claim_delegate(&path, &session_dir))
            .await
            .context("trigger claim task failed")??;
        let Some(mut claimed) = claimed else { return Ok(()) };
        return self.start_claimed_delegate(&mut claimed, Some(message)).await;
      }
      message.push_str(" The delegated task was not started.");
    }
    // Only a trigger with remote targets gains the end fields. A local or pure-delay trigger keeps its plain line.
    let fire_log = has_remote_target(&fresh.watch_targets)
      .then(|| build_fire_log(&fresh, fired_at, &outcome.remote_ends, recovered));
    self.fire_task_tree(&mut fresh, &message).await?;
    self.stamp_fired(&mut fresh, outcome.reason, fire_log).await?;
    self.github.forget(&fresh.id);
    Ok(())
  }

  pub(super) async fn wait_with_pidfd(
    &self,
    trigger: &PendingTrigger,
    targets: &[LocalPid],
  ) -> anyhow::Result<WaitGroupOutcome> {
    let mut finished = Vec::new();
    let mut watch_failed = false;
    let mut waiting = Vec::new();
    let mut join_set = JoinSet::new();
    let targets_by_pid =
      targets.iter().map(|target| (target.pid, target.clone())).collect::<HashMap<_, _>>();
    for target in targets {
      match open_pidfd(target.pid) {
        Ok(fd) => {
          let index = waiting.len();
          waiting.push(Some(target.pid));
          join_set.spawn(async move {
            // SAFETY: `fd` owns one pidfd and remains inside `AsyncFd` until it is dropped.
            let async_fd = unsafe { AsyncFd::register_with_interest(fd, Interest::READABLE) }
              .map_err(|error| error.into_parts().1)?;
            let mut ready = async_fd.readable().await?;
            ready.clear_ready();
            Ok::<usize, io::Error>(index)
          });
        }
        Err(error) if is_process_gone(&error) => {
          let finish = self.local_finished_label(&targets_by_pid[&target.pid], true).await;
          watch_failed |= finish.failed;
          finished.push(finish.label);
        }
        Err(error) => return Err(error).with_context(|| format!("pidfd_open {}", target.pid)),
      }
    }
    let deadline = Instant::now() + remaining_until(trigger.fire_at);
    while !join_set.is_empty() {
      tokio::select! {
        _ = sleep_until(deadline) => break,
        result = join_set.join_next() => {
          let Some(result) = result else { break };
          let index = result.context("pidfd waiter task failed")?.context("pidfd readiness failed")?;
          let pid = waiting[index].take().expect("each pidfd waiter completes once");
          let target = &targets_by_pid[&pid];
          let finish = self.local_finished_label(target, false).await;
          watch_failed |= finish.failed;
          finished.push(finish.label);
        }
      }
    }
    join_set.abort_all();
    while let Some(result) = join_set.join_next().await {
      if let Err(error) = result
        && !error.is_cancelled()
      {
        return Err(error).context("pidfd waiter cleanup failed");
      }
    }
    let renewable = waiting
      .into_iter()
      .flatten()
      .map(|pid| {
        let target = &targets_by_pid[&pid];
        WatchTarget::LocalPid {
          pid,
          exit_file: target.exit_file.clone(),
          log: target.log.clone(),
          pid_start: target.pid_start.clone(),
        }
      })
      .collect::<Vec<_>>();
    let still_alive = renewable.iter().map(alive_label).collect();
    Ok(WaitGroupOutcome {
      finished,
      still_alive,
      held: Vec::new(),
      remote_ends: Vec::new(),
      renewable,
      watch_failed,
    })
  }

  pub(super) async fn wait_with_remote_probe(
    &self,
    trigger: &PendingTrigger,
    targets: &[RemotePid],
  ) -> anyhow::Result<WaitGroupOutcome> {
    let mut remaining: Vec<(String, i64, RemotePid)> = Vec::new();
    for target in targets {
      if let Some((_, _, previous)) =
        remaining.iter_mut().find(|(host, pid, _)| host == &target.host && pid == &target.pid)
      {
        *previous = target.clone();
      } else {
        remaining.push((target.host.clone(), target.pid, target.clone()));
      }
    }
    let keys = remaining
      .iter()
      .map(|(host, pid, _)| HeldTarget::Pid { host: host.clone(), pid: *pid })
      .collect();
    let mut held = self.held.watch(&trigger.id, keys);
    let mut finished = Vec::new();
    let mut watch_failed = false;
    let mut remote_ends = Vec::new();
    let mut step = 0;
    // The next interval probe keeps the schedule it has without a held session: a held end never moves it.
    let mut next_probe =
      Instant::now() + self.remote_interval(step).min(remaining_until(trigger.fire_at));
    loop {
      if remaining_until(trigger.fire_at).is_zero() {
        break;
      }
      tokio::select! {
        _ = sleep_until(next_probe) => {
          if remaining_until(trigger.fire_at).is_zero() {
            break;
          }
          let probes = remaining.iter().map(|(_, _, target)| {
            // A pid-only target's end file rides this probe: the DEAD answer reads and deletes it in the same ssh.
            let end_read = target.exit_file.is_none().then(|| end_record::end_file_word(&trigger.id, target.pid));
            let remote = pid_probe_command(target, None, end_read.as_deref());
            async move { self.ssh_probe_pid(target, &trigger.id, SshPurpose::Probe, &remote).await }
          });
          let results = join_all(probes).await;
          let mut keep = Vec::new();
          let remaining_outcomes = remaining.into_iter().zip(results);
          for ((host, pid, target), outcome) in remaining_outcomes {
            if outcome.status == ProbeStatus::Dead {
              let (finish, end) =
                self.remote_finish(&target, &trigger.id, &outcome, OffsetDateTime::now_utc()).await;
              watch_failed |= finish.failed;
              finished.push(finish.label);
              remote_ends.push(end);
            } else {
              if outcome.status != ProbeStatus::Alive {
                tracing::debug!(
                  target: TRIGGERS_LOG_TARGET,
                  trigger_id = %trigger.id,
                  host,
                  pid,
                  raw = outcome.raw.trim(),
                  "remote_probe_transient_error"
                );
              }
              keep.push((host, pid, target));
            }
          }
          remaining = keep;
          step += 1;
          if remaining.is_empty() {
            break;
          }
          next_probe = Instant::now() + self.remote_interval(step).min(remaining_until(trigger.fire_at));
        }
        end = held.recv() => {
          let HeldEnd::Pid { host, pid } = end else {
            unreachable!("a pid wait watches only pid ends");
          };
          let Some(index) = remaining.iter().position(|(held_host, held_pid, _)| held_host == &host && *held_pid == pid)
          else {
            continue;
          };
          tracing::info!(target: TRIGGERS_LOG_TARGET, trigger_id = %trigger.id, host = %host, pid, "held_end_received");
          let target = remaining[index].2.clone();
          let outcome = self.held_readback_pid(&target, &trigger.id).await;
          if outcome.status == ProbeStatus::Dead {
            let (finish, end) = self.remote_finish(&target, &trigger.id, &outcome, OffsetDateTime::now_utc()).await;
            watch_failed |= finish.failed;
            finished.push(finish.label);
            remote_ends.push(end);
            remaining.remove(index);
            if remaining.is_empty() {
              break;
            }
          } else {
            tracing::debug!(
              target: TRIGGERS_LOG_TARGET,
              trigger_id = %trigger.id,
              host = %host,
              pid,
              raw = outcome.raw.trim(),
              "held_readback_not_dead"
            );
            // The registry dropped this target when it dispatched the end, so a readback that still finds it alive
            // must put it back. Otherwise only the interval probe watches it.
            held.resubscribe(HeldTarget::Pid { host, pid });
          }
        }
      }
    }
    let renewable = remaining
      .into_iter()
      .map(|(host, pid, target)| WatchTarget::RemotePid {
        host,
        pid,
        exit_file: target.exit_file,
        log: target.log,
        pid_start: target.pid_start,
      })
      .collect::<Vec<_>>();
    let still_alive = renewable.iter().map(alive_label).collect();
    Ok(WaitGroupOutcome {
      finished,
      still_alive,
      held: Vec::new(),
      remote_ends,
      renewable,
      watch_failed,
    })
  }

  pub(super) async fn wait_with_sacct(
    &self,
    trigger: &PendingTrigger,
    targets: &[SlurmJob],
  ) -> anyhow::Result<WaitGroupOutcome> {
    // One wait group per host, in first-seen order. A job id repeated under a host joins its group once.
    let mut groups: Vec<(Option<String>, Vec<i64>, HashSet<i64>)> = Vec::new();
    let mut group_indexes: HashMap<Option<String>, usize> = HashMap::new();
    for target in targets {
      if let Some(index) = group_indexes.get(&target.host).copied() {
        let (_, ids, seen) = &mut groups[index];
        if seen.insert(target.job_id) {
          ids.push(target.job_id);
        }
      } else {
        let index = groups.len();
        group_indexes.insert(target.host.clone(), index);
        groups.push((target.host.clone(), vec![target.job_id], HashSet::from([target.job_id])));
      }
    }
    let mut waits = FuturesUnordered::new();
    for (host, ids, _) in &groups {
      waits.push(self.wait_sacct_group(trigger, host.as_deref(), ids.clone()));
    }
    let mut outcome = WaitGroupOutcome {
      finished: Vec::new(),
      still_alive: Vec::new(),
      held: Vec::new(),
      remote_ends: Vec::new(),
      renewable: Vec::new(),
      watch_failed: false,
    };
    while let Some(result) = waits.next().await {
      let group = result?;
      outcome.finished.extend(group.finished);
      outcome.still_alive.extend(group.still_alive);
      outcome.held.extend(group.held);
      outcome.remote_ends.extend(group.remote_ends);
      outcome.renewable.extend(group.renewable);
      if !outcome.held.is_empty() {
        return Ok(outcome);
      }
    }
    Ok(outcome)
  }

  pub(super) async fn wait_sacct_group(
    &self,
    trigger: &PendingTrigger,
    host: Option<&str>,
    mut remaining: Vec<i64>,
  ) -> anyhow::Result<WaitGroupOutcome> {
    remaining.sort_unstable();
    if host.is_none() && !program_available(&self.probe_programs.sacct) {
      tracing::warn!(target: TRIGGERS_LOG_TARGET, trigger_id = %trigger.id, job_ids = ?remaining, "slurm_watch_no_sacct_skip");
      sleep(remaining_until(trigger.fire_at)).await;
      return Ok(WaitGroupOutcome {
        finished: Vec::new(),
        still_alive: remaining.iter().map(|job_id| slurm_label(None, *job_id)).collect(),
        held: Vec::new(),
        remote_ends: Vec::new(),
        renewable: Vec::new(),
        watch_failed: false,
      });
    }
    let keys = match host {
      Some(host) => remaining
        .iter()
        .map(|job_id| HeldTarget::Slurm { host: host.to_string(), job_id: *job_id })
        .collect(),
      None => Vec::new(),
    };
    let mut session_watch = self.held.watch(&trigger.id, keys);
    let mut outcome = WaitGroupOutcome {
      finished: Vec::new(),
      still_alive: Vec::new(),
      held: Vec::new(),
      remote_ends: Vec::new(),
      renewable: Vec::new(),
      watch_failed: false,
    };
    let mut step = 0;
    let mut last_success = Instant::now();
    let mut next_probe = Instant::now();
    loop {
      tokio::select! {
        _ = sleep_until(next_probe) => {
          let reading = self.probe_sacct(&remaining, &trigger.id, host, SshPurpose::Probe).await;
          if let Some(error) = &reading.error {
            tracing::debug!(target: TRIGGERS_LOG_TARGET, trigger_id = %trigger.id, host = host.unwrap_or(""), %error, "sacct_probe_transient_error");
            let dark_for = last_success.elapsed();
            if host.is_some() && dark_for >= self.timing.remote_sacct_grace {
              tracing::warn!(
                target: TRIGGERS_LOG_TARGET,
                trigger_id = %trigger.id,
                host = host.unwrap_or_default(),
                dark_seconds = dark_for.as_secs(),
                %error,
                "slurm_watch_host_unreachable"
              );
              let note = probe_error_note(error);
              outcome.still_alive = remaining
                .iter()
                .map(|job_id| {
                  format!("{} (unreachable {}m: {})", slurm_label(host, *job_id), dark_for.as_secs() / 60, note)
                })
                .collect();
              return Ok(outcome);
            }
          } else {
            last_success = Instant::now();
          }
          remaining = self.settle_sacct(trigger, host, &reading, remaining, &mut outcome);
          if remaining.is_empty() || !outcome.held.is_empty() || remaining_until(trigger.fire_at).is_zero() {
            break;
          }
          let sleep_for = if host.is_none() { self.timing.sacct_interval } else { self.remote_interval(step) };
          next_probe = Instant::now() + sleep_for.min(remaining_until(trigger.fire_at));
          step += 1;
        }
        end = session_watch.recv() => {
          let HeldEnd::Slurm { job_id, state, .. } = end else {
            unreachable!("a Slurm wait watches only Slurm ends");
          };
          if !remaining.contains(&job_id) {
            continue;
          }
          tracing::info!(
            target: TRIGGERS_LOG_TARGET,
            trigger_id = %trigger.id,
            host = host.unwrap_or(""),
            job_id,
            state = %state,
            "held_end_received"
          );
          let reading = self.probe_sacct(&remaining, &trigger.id, host, SshPurpose::Readback).await;
          if let Some(error) = &reading.error {
            tracing::debug!(target: TRIGGERS_LOG_TARGET, trigger_id = %trigger.id, host = host.unwrap_or(""), %error, "held_readback_failed");
          }
          remaining = self.settle_sacct(trigger, host, &reading, remaining, &mut outcome);
          if remaining.is_empty() || !outcome.held.is_empty() {
            break;
          }
          // A job the readback could not settle stays in the wait, and the registry dropped it when it dispatched
          // the end, so the watch takes it back. Otherwise only the interval probe watches it.
          if let (Some(host), true) = (host, remaining.contains(&job_id)) {
            session_watch.resubscribe(HeldTarget::Slurm { host: host.to_string(), job_id });
          }
        }
      }
    }
    outcome.renewable = remaining
      .iter()
      .map(|job_id| WatchTarget::SlurmJob { host: host.map(str::to_string), job_id: *job_id })
      .collect();
    outcome.still_alive = outcome.renewable.iter().map(alive_label).collect();
    Ok(outcome)
  }

  /// The effect of one Slurm probe reading on the jobs a wait still watches. A terminal row finishes its job with the
  /// end reading the same ssh answered, a held job is reported as needing attention, and every other job stays. The
  /// returned list is the jobs that still wait.
  pub(super) fn settle_sacct(
    &self,
    trigger: &PendingTrigger,
    host: Option<&str>,
    reading: &SacctReading,
    remaining: Vec<i64>,
    outcome: &mut WaitGroupOutcome,
  ) -> Vec<i64> {
    let mut keep = Vec::new();
    for job_id in remaining {
      let Some(row) = reading.states.get(&job_id) else {
        keep.push(job_id);
        continue;
      };
      let state_key = row.state.split_whitespace().next().unwrap_or_default();
      if SLURM_TERMINAL_STATES.contains(&state_key) {
        let label = format!("{}: {} {}", slurm_label(host, job_id), row.state, row.exit_code);
        outcome.finished.push(label);
        // The sacct readback ssh that answered this row is also the ssh the end conversion measures.
        if let Some(host) = host {
          outcome.remote_ends.push(self.sacct_end_reading(
            &trigger.id,
            host,
            job_id,
            reading,
            OffsetDateTime::now_utc(),
          ));
        }
      } else if let Some(reason) = reading.held_reason(job_id, state_key) {
        // A held job never starts without an operator, so it is reported now instead of at the deadline.
        outcome.held.push(format!("{}: {} ({reason})", slurm_label(host, job_id), row.state));
      } else if SLURM_ACTIVE_STATES.contains(&state_key) {
        keep.push(job_id);
      } else {
        tracing::warn!(target: TRIGGERS_LOG_TARGET, trigger_id = %trigger.id, job_id, state = %row.state, "slurm_unknown_state");
        keep.push(job_id);
      }
    }
    keep
  }

  /// The end reading one terminal remote slurm row carries: the `End` column names the remote host's local zone,
  /// which the same readback ssh printed. A row without a readable end logs a warning naming the trigger and
  /// leaves the fire untouched.
  pub(super) fn sacct_end_reading(
    &self,
    trigger_id: &str,
    host: &str,
    job_id: i64,
    reading: &SacctReading,
    seen_gone_at: OffsetDateTime,
  ) -> RemoteTargetEnd {
    let label = slurm_label(Some(host), job_id);
    let end_raw = reading.states.get(&job_id).and_then(|row| row.end_raw.as_deref());
    let parts = (end_raw, reading.prefix.zone_seconds, reading.prefix.now_ns, reading.local_mid_ns);
    if let (Some(end_raw), Some(zone), Some(now_ns), Some(local_mid_ns)) = parts
      && let Some(end_remote_ns) = end_record::sacct_end_remote_ns(end_raw, zone)
    {
      return end_reading_or_warn(
        end_remote_ns,
        now_ns,
        local_mid_ns,
        EndSource::SacctEnd,
        seen_gone_at,
        trigger_id,
        &label,
      )
      .unwrap_or_else(|| seen_gone_only(seen_gone_at));
    }
    tracing::warn!(target: TRIGGERS_LOG_TARGET, trigger_id, target = %label, "remote_end_read_failed");
    seen_gone_only(seen_gone_at)
  }

  pub(super) fn remote_interval(&self, step: usize) -> Duration {
    let base =
      self.timing.remote_intervals.get(step).copied().unwrap_or(self.timing.remote_plateau);
    let noise = if self.timing.noise_max_seconds == 0 {
      0
    } else {
      (SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system time is after the Unix epoch")
        .subsec_nanos() as u64)
        % (self.timing.noise_max_seconds + 1)
    };
    base + Duration::from_secs(noise)
  }
}
