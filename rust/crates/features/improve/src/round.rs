//! A round after its first run: the runs that continue it until it declares a stop or leaves no pending trigger.
//!
//! A round's worker waits for a job by registering a trigger and ending its turn. The round then stays open. When the
//! trigger fires, an iteration run that claims the trigger's input continues the round in the same conversation and
//! worktree. Those runs have the stable request ids `<first run's request id>:wake:<k>` for k = 1, 2, ..., so a
//! restarted server follows the ones that exist and launches none twice. The target check waits the same way.

use std::path::Path;
use std::time::Duration;

use anyhow::Context;
use charliebot_agents::slot_failure;
use charliebot_agents::slot_selector::SelectionContext;
use charliebot_core::event_types;
use charliebot_services::sequence::QuotaFailure;
use charliebot_store::compact::CompactValue;
use charliebot_store::metadata::UtcDateTime;
use charliebot_store::run_records::{RunOutcomeKind, RunRecord};
use charliebot_store::trigger_files::{self, IDLE_CHECK_PREFIX, TriggerStatus};
use charliebot_store::{control_events, layout};

use crate::launch::{Launcher, Pin, register_iteration_run};
use crate::outside_stop::{self, Followed};

/// How often a waiting loop looks for its trigger's fire and for a user's stop.
const WAIT_POLL: Duration = Duration::from_millis(500);

/// One chain of runs: a round, or a round's target check.
pub(crate) struct Chain<'a> {
  /// The request id of the chain's first run.
  pub request_id: String,
  pub position: i64,
  /// The text that a run which cannot resume the conversation starts from.
  pub prompt: &'a str,
  /// A check's first run moves to another member on a refused launch; a round's first run is the loop's own to handle.
  pub relaunches_first: bool,
}

/// How a chain ended.
pub(crate) enum ChainEnd {
  /// The run that the chain is judged by, and its outcome.
  Judged {
    run: Box<RunRecord>,
    outcome: String,
  },
  StoppedAgain {
    run: Box<RunRecord>,
  },
  Withheld {
    run_id: String,
    reason: String,
  },
  /// No backend member can take the next run.
  Exhausted {
    reason: String,
  },
}

/// Follows a chain from its first run's settlement to its end. With `may_wait` off, only the runs that already exist
/// are followed.
pub(crate) async fn follow(
  launcher: &Launcher<'_>,
  chain: &Chain<'_>,
  first: RunRecord,
  outcome: String,
  may_wait: bool,
) -> anyhow::Result<ChainEnd> {
  let Launcher { spec, tree, executor, .. } = *launcher;
  let since = first.started_at;
  let (mut run, mut outcome) =
    match outside_stop::follow_continuation(executor, tree, spec.child_id, first, outcome).await? {
      Followed::Judged { run, outcome } => (run, outcome),
      Followed::Withheld { run_id, reason } => return Ok(ChainEnd::Withheld { run_id, reason }),
      Followed::StoppedAgain { run } => {
        return Ok(ChainEnd::StoppedAgain { run: Box::new(run) });
      }
    };
  let mut members_left = Vec::new();
  for k in 1.. {
    let request_id = format!("{}:wake:{k}", chain.request_id);
    let id = control_events::stable_run_id(spec.child_id, &request_id);
    let wake = match tree.get_run(spec.child_id, &id).await? {
      Some(wake) => wake,
      None => {
        let succeeded = outcome == RunOutcomeKind::Success.as_str();
        let refused = !succeeded && run.pid.is_none() && (chain.relaunches_first || k > 1);
        let previous = run.backend.clone().context("an iteration run records its backend")?;
        let (inputs, member) = if refused && let Some(pool_id) = launcher.pool_id {
          let Some(failure) = launcher.adapter.take_quota_failure(spec.child_id, &run.id) else {
            break;
          };
          record_failure(launcher, &previous, &failure).await?;
          members_left.push(previous);
          let selector = launcher.pool.selector(launcher.cfg);
          let context = SelectionContext::new(UtcDateTime::now()).excluding(&members_left);
          match selector.select(pool_id, &context)?.choice {
            Some(member) => {
              (run.input_event_ids.clone(), (member.option.id, Some(member.option.model)))
            }
            None => {
              let now = SelectionContext::new(UtcDateTime::now());
              return Ok(ChainEnd::Exhausted {
                reason: selector.exhausted_message(pool_id, &now)?,
              });
            }
          }
        } else if succeeded && may_wait {
          if charliebot_tasks::worker_blocker::read_report(&tree.run_dir(spec.child_id, &run.id))?
            .is_some()
          {
            break;
          }
          let Some(since) = since else { break };
          let Some(inputs) = wait_for_fire(launcher, since).await? else { break };
          let mut member = (previous, run.model.clone());
          if let Some(pool_id) = launcher.pool_id {
            let selector = launcher.pool.selector(launcher.cfg);
            let context = SelectionContext::new(UtcDateTime::now());
            if selector.cooling_until(&member.0, &context)?.is_some() {
              match selector.select(pool_id, &context)?.choice {
                Some(other) => member = (other.option.id, Some(other.option.model)),
                None => {
                  return Ok(ChainEnd::Exhausted {
                    reason: selector.exhausted_message(pool_id, &context)?,
                  });
                }
              }
            }
          }
          (inputs, member)
        } else {
          break;
        };
        let pinned = |field: &Option<String>| {
          field.clone().context("an iteration run is pinned to its worktree")
        };
        let (repo, base, branch, worktree) = (
          pinned(&run.repo_path)?,
          pinned(&run.base_branch)?,
          pinned(&run.branch_name)?,
          pinned(&run.worktree_path)?,
        );
        let pin = Pin {
          backend: &member.0,
          model: member.1.as_deref(),
          repo_path: &repo,
          base_branch: &base,
          work_branch: &branch,
          worktree_path: &worktree,
        };
        register_iteration_run(launcher, &request_id, chain.position, inputs, &pin).await?
      }
    };
    let mut settled = tree.terminal_outcome_of(spec.child_id, &wake.id).await?;
    if settled.is_none() {
      if wake.pid.is_none() && launcher.stopped()? {
        break;
      }
      let settlement =
        executor.launch_and_settle(spec.child_id, &wake.id, Some(chain.prompt)).await?;
      if let Some(reason) = settlement.withheld {
        if launcher.stopped()? {
          break;
        }
        return Ok(ChainEnd::Withheld { run_id: wake.id, reason });
      }
      settled = settlement.outcome;
    }
    let wake = tree
      .read_run_sync(spec.child_id, &wake.id)?
      .context("the continuing run disappeared after its launch settled")?;
    let settled = settled.context("the continuing run's launch settled with no outcome")?;
    match outside_stop::follow_continuation(executor, tree, spec.child_id, wake, settled).await? {
      Followed::Judged { run: judged, outcome: judged_outcome } => {
        (run, outcome) = (judged, judged_outcome);
      }
      Followed::Withheld { run_id, reason } => {
        if launcher.stopped()? {
          break;
        }
        return Ok(ChainEnd::Withheld { run_id, reason });
      }
      Followed::StoppedAgain { run } => {
        return Ok(ChainEnd::StoppedAgain { run: Box::new(run) });
      }
    }
  }
  Ok(ChainEnd::Judged { run: Box::new(run), outcome })
}

/// Records a member's failure on the ledger. A token shortage has no reason and records no member out.
pub(crate) async fn record_failure(
  launcher: &Launcher<'_>,
  backend: &str,
  failure: &QuotaFailure,
) -> anyhow::Result<()> {
  let Some(reason) = failure.reason.as_deref() else { return Ok(()) };
  let meta = launcher
    .tree
    .load_meta(launcher.spec.child_id)
    .await?
    .context("the loop's child has no metadata")?;
  slot_failure::record_session_failure(
    &launcher.pool.selector(launcher.cfg),
    &meta,
    backend,
    failure.account_label.as_deref(),
    reason,
    &failure.message,
    failure.resets_at,
    UtcDateTime::now(),
  )?;
  Ok(())
}

/// Waits until a trigger that the loop's child registered since `since` has fired, and returns the fired inputs that no
/// run has claimed. `None` when no such trigger is pending or the loop is stopped.
async fn wait_for_fire(
  launcher: &Launcher<'_>,
  since: UtcDateTime,
) -> anyhow::Result<Option<Vec<String>>> {
  let Launcher { spec, cfg, tree, adapter, .. } = *launcher;
  let directory = layout::triggers_dir(&cfg.sessions_dir().join(spec.child_id));
  loop {
    if adapter.is_letting_go() || tree.startup_stop().is_cancelled() {
      anyhow::bail!("the server is going down during a round's wait");
    }
    if launcher.stopped()? {
      return Ok(None);
    }
    let triggers = registered_since(&directory, since)?;
    if triggers.is_empty() {
      return Ok(None);
    }
    // The inputs are read after the triggers: a fire admits its input before it marks the trigger fired.
    let claimed: Vec<String> = tree
      .list_run_records_sync(spec.child_id)?
      .into_iter()
      .flat_map(|run| run.input_event_ids)
      .collect();
    let fired: Vec<String> = tree
      .load_events_sync(spec.child_id)?
      .iter()
      .filter(|event| {
        event.get("type").and_then(CompactValue::as_str) == Some(event_types::SCHEDULED_TRIGGER)
      })
      .filter_map(|event| event.get("id").and_then(CompactValue::as_str).map(str::to_string))
      .filter(|id| triggers.iter().any(|(trigger, _)| trigger == id) && !claimed.contains(id))
      .collect();
    if !fired.is_empty() {
      return Ok(Some(fired));
    }
    if triggers.iter().all(|(_, status)| *status != TriggerStatus::Pending) {
      return Ok(None);
    }
    tokio::time::sleep(WAIT_POLL).await;
  }
}

fn registered_since(
  directory: &Path,
  since: UtcDateTime,
) -> anyhow::Result<Vec<(String, TriggerStatus)>> {
  Ok(
    trigger_files::read_trigger_files(directory)?
      .into_iter()
      .filter(|trigger| trigger.created_at >= since && !trigger.id.starts_with(IDLE_CHECK_PREFIX))
      .map(|trigger| (trigger.id, trigger.status))
      .collect(),
  )
}
