//! What a queued head passes before it enters the landing queue: the gate of its pull request checks (`head_gate`) and
//! the base's pre-land check (`pre_land`). Both run at once, with no queue entry and no turn, so no other landing waits
//! for them. The first that fails ends the landing, and the other is stopped. A newer `land` call that replaces the
//! landing also stops a running check, which frees the session's checkout for the newer head's check: a cancel of the
//! wake does not reach this command, which runs in the process group of its own `timeout`.
//!
//! A landing whose record names a queue entry passed both checks before it entered. A command that resumes such an entry,
//! as one that re-executed on a new release does, runs no pre-land check again: a run of minutes would leave the entry
//! with no heartbeat, and the queue would drop it.

use charliebot_core::git::remote_ref;

use super::head_gate;
use super::pre_land::{self, PRE_LAND_TIMEOUT, Verdict};
use super::queue_round::{Lane, Round, stopped_record};
use super::record::{
  LandingRecord, NewFailure, QueueEnd, STATE_CI_FAILED, STATE_CI_TIMEOUT, superseded,
  write_queued_record,
};
use super::shared::LandRemote;
use crate::land_queue::{QueueOrder, order_at_front, order_now};
use crate::review_text;

/// The queue order of a queued landing's head, read after both checks, so an entry never orders by a time at which it
/// was not ready to write. A check that stops the head returns the end of the queued command, whose record replaces
/// `waiting`.
pub(super) async fn queue_order<R: LandRemote>(
  lane: &Lane<'_>,
  round: &Round,
  remote: &R,
) -> anyhow::Result<Result<QueueOrder, QueueEnd>> {
  let script = if lane.prev.queue_ref.is_some() {
    None
  } else {
    let published = review_text::review_published_branch(&lane.ctx.base_branch);
    // The base ref as the `land` call that registered this command fetched it: the checkout shares the repository's refs.
    pre_land::declared(&lane.ctx.worktree, &remote_ref(published)).await?
  };
  let gate = head_gate::judge_queued(lane, round, remote);
  let check = pre_land_stop(lane, round, script.as_deref());
  tokio::pin!(gate, check);
  let mut repairs = None;
  let mut checked = false;
  let stop = loop {
    tokio::select! {
      judged = &mut gate, if repairs.is_none() => match judged? {
        Ok(found) => repairs = Some(found),
        Err(record) => break record,
      },
      stopped = &mut check, if !checked => match stopped? {
        None => checked = true,
        Some(record) => break record,
      },
      replaced = until_superseded(lane), if !checked => {
        replaced?;
        return Ok(Err(QueueEnd::Superseded));
      }
    }
    if let Some(repairs) = repairs
      && checked
    {
      return Ok(Ok(if repairs { order_at_front() } else { order_now()? }));
    }
  };
  if !write_queued_record(&lane.ctx.session_dir, lane.queued, &stop)? {
    return Ok(Err(QueueEnd::Superseded));
  }
  Ok(Err(QueueEnd::Record(Box::new(stop))))
}

/// Returns once a newer `land` call replaced the landing of the queued head.
async fn until_superseded(lane: &Lane<'_>) -> anyhow::Result<()> {
  while !superseded(&lane.ctx.session_dir, lane.queued)? {
    tokio::time::sleep(lane.cadence.poll).await;
  }
  Ok(())
}

/// Runs `script` on the queued head. `None` when it passes or there is none; else the record that ends the landing.
async fn pre_land_stop(
  lane: &Lane<'_>,
  round: &Round,
  script: Option<&str>,
) -> anyhow::Result<Option<LandingRecord>> {
  let Some(script) = script else {
    return Ok(None);
  };
  Ok(match pre_land::run(lane.ctx, script, &round.sha, PRE_LAND_TIMEOUT).await? {
    Verdict::Passed => None,
    Verdict::Failed { failed, cause } => {
      let failures = failed
        .into_iter()
        .map(|check| NewFailure { check, test: None, step: None, url: None, cut_off: None })
        .collect();
      Some(LandingRecord {
        new_failures: Some(failures),
        error: Some(cause),
        ..stopped_record(lane, round, STATE_CI_FAILED)
      })
    }
    Verdict::TimedOut { cause } => {
      Some(LandingRecord { error: Some(cause), ..stopped_record(lane, round, STATE_CI_TIMEOUT) })
    }
  })
}
