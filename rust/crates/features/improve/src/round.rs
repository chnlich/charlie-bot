//! A round after its first run: the runs that continue it until it declares a stop or leaves no pending trigger.
//!
//! A round's worker waits for a job by registering a trigger and ending its turn. The round then stays open. When the
//! trigger fires, an iteration run that claims the trigger's input continues the round in the same conversation and
//! worktree. Those runs have the stable request ids `<first run's request id>:wake:<k>` for k = 1, 2, ..., so a
//! restarted server follows the ones that exist and launches none twice. The target check waits the same way.

use std::time::Duration;

use anyhow::Context;
use charliebot_agents::slot_failure;
use charliebot_agents::slot_selector::SelectionContext;
use charliebot_services::sequence::QuotaFailure;
use charliebot_store::compact::CompactValue;
use charliebot_store::metadata::UtcDateTime;
use charliebot_store::run_records::{RunOutcomeKind, RunRecord};
use charliebot_store::trigger_files::{self, TriggerStatus};
use charliebot_store::{control_events, layout};
use charliebot_tasks::worker_blocker;

use crate::launch::{Launcher, Pin, register_iteration_run};
use crate::outside_stop::{self, Followed};

/// How often a waiting loop looks for its trigger's fire and for a user's stop.
const WAIT_POLL: Duration = Duration::from_millis(500);

/// One chain of runs: a round, or a round's target check.
pub(crate) struct Chain<'a> {
  /// The request id of the chain's first run.
  pub request_id: &'a str,
  pub position: i64,
  pub pin: Pin<'a>,
  /// The text that a run which cannot resume the conversation starts from.
  pub prompt: &'a str,
  /// A check's first run moves to another member on a refused launch; a round's first run is the loop's own to handle.
  pub relaunches_first: bool,
}

/// Follows a chain from its first run to its end. With `may_wait` off, only the runs that already exist are followed.
/// `None` when the loop was stopped before the first run started.
pub(crate) async fn follow(
  launcher: &Launcher<'_>,
  chain: &Chain<'_>,
  first: &RunRecord,
  may_wait: bool,
) -> anyhow::Result<Option<Followed>> {
  let Launcher { spec, tree, .. } = *launcher;
  let mut end = outside_stop::settle(launcher, first, chain.prompt).await?;
  let mut members_left = Vec::new();
  for k in 1.. {
    let Some(Followed::Judged { run, outcome }) = &end else { break };
    let request_id = format!("{}:wake:{k}", chain.request_id);
    let id = control_events::stable_run_id(spec.child_id, &request_id);
    let wake = match tree.get_run(spec.child_id, &id).await? {
      Some(wake) => wake,
      None => {
        let succeeded = outcome == RunOutcomeKind::Success.as_str();
        let refused = !succeeded && run.pid.is_none() && (chain.relaunches_first || k > 1);
        let previous = run.backend.as_deref().context("an iteration run records its backend")?;
        let mut inputs = run.input_event_ids.clone();
        let mut other = None;
        if refused && launcher.pool_id.is_some() {
          let failure = launcher.adapter.take_quota_failure(spec.child_id, &run.id);
          let Some(failure) = failure else { break };
          record_failure(launcher, previous, &failure).await?;
          members_left.push(previous.to_string());
          other = Some(launcher.next_member(&members_left)?);
        } else if succeeded && may_wait {
          if worker_blocker::read_report(&tree.run_dir(spec.child_id, &run.id))?.is_some() {
            break;
          }
          let Some(fired) = wait_for_fire(launcher, &first.id).await? else { break };
          inputs = fired;
          let selector = launcher.pool.selector(launcher.cfg);
          let now = SelectionContext::new(UtcDateTime::now());
          if launcher.pool_id.is_some() && selector.cooling_until(previous, &now)?.is_some() {
            other = Some(launcher.next_member(&[])?);
          }
        } else {
          break;
        }
        let option = match other.transpose() {
          Ok(member) => member.map(|member| member.option),
          Err(reason) => return Ok(Some(Followed::Exhausted { reason })),
        };
        let pin = match &option {
          Some(option) => Pin { backend: &option.id, model: Some(&option.model), ..chain.pin },
          None => Pin { backend: previous, model: run.model.as_deref(), ..chain.pin },
        };
        register_iteration_run(launcher, &request_id, chain.position, inputs, &pin).await?
      }
    };
    // A stop that kept the wake from starting leaves the chain judged by the run before it.
    let Some(next) = outside_stop::settle(launcher, &wake, chain.prompt).await? else { break };
    end = Some(next);
  }
  Ok(end)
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

/// Waits until a trigger that the loop's child registered since the run `first_id` started has fired, and returns the
/// fired inputs that no run has claimed. `None` when no such trigger is pending or the loop is stopped.
async fn wait_for_fire(
  launcher: &Launcher<'_>,
  first_id: &str,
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
    let runs = tree.list_run_records_sync(spec.child_id)?;
    let since = runs.iter().find(|run| run.id == first_id).and_then(|run| run.started_at);
    let mut triggers = trigger_files::read_trigger_files(&directory)?;
    triggers.retain(|trigger| since.is_some_and(|since| trigger.created_at >= since));
    // The inputs are read after the triggers: a fire admits its input before it marks the trigger fired.
    let fired: Vec<String> = tree
      .load_events_sync(spec.child_id)?
      .iter()
      .filter_map(|event| event.get("id").and_then(CompactValue::as_str).map(str::to_string))
      .filter(|id| triggers.iter().any(|trigger| trigger.id == *id))
      .filter(|id| !runs.iter().any(|run| run.input_event_ids.contains(id)))
      .collect();
    if !fired.is_empty() {
      return Ok(Some(fired));
    }
    if triggers.iter().all(|trigger| trigger.status != TriggerStatus::Pending) {
      return Ok(None);
    }
    tokio::time::sleep(WAIT_POLL).await;
  }
}
