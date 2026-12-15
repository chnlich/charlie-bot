//! The work that a due occurrence of a task already holds in the store.
//!
//! A fire admits its work and then writes its occurrence to the task's slot. A restart between the two leaves the
//! occurrence due again while its own trigger input or step 0 run is in the store. Read as a previous round, that work
//! would skip the occurrence, although it was delivered or registered. This module finds such work for one occurrence,
//! read from the store only; the scheduler decides what each kind of work means for the occurrence.

use charliebot_services::FeatureContext;
use charliebot_store::CompactValue;
use charliebot_store::control_events::{stable_run_id, stable_task_id};
use charliebot_store::run_records::terminal_outcome;
use charliebot_tasks::dispatch::Dispatcher;

use crate::config::ScheduledTaskConfig;
use crate::firing::{firing_ref, round_request_id};
use crate::{rounds, trigger_retry};

/// The error text of a step 0 run that never launched before its occurrence was recorded.
pub(crate) const UNLAUNCHED_STEP_ZERO_ERROR: &str =
  "the server restarted before this fire's step 0 launched; the fire is not retried";

/// The work that one due occurrence holds in the store.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AdmittedOccurrence {
  /// A prompt task's trigger input for the occurrence is queued, claimed by a live run, or already consumed without a retry.
  PromptInput,
  /// A steps task's step 0 run for the occurrence has a process, or a terminal fact.
  StepZeroStarted,
  /// A steps task's step 0 run for the occurrence is registered with neither a process nor a terminal fact.
  StepZeroUnlaunched { leaf_id: String, run_id: String },
}

/// The work that the store holds for occurrence `firing` of `task` under `session_id`, or `None` when it holds none.
/// A task with a prompt takes the prompt's branch, as `execute_task` does; a handler holds no work.
pub(crate) fn admitted_occurrence(
  features: &FeatureContext,
  dispatcher: &Dispatcher,
  task: &ScheduledTaskConfig,
  session_id: &str,
  firing: &str,
) -> anyhow::Result<Option<AdmittedOccurrence>> {
  if task.is_prompt() {
    let input_id = firing_ref(task, firing);
    if rounds::input_in_flight(features, dispatcher, session_id, |id| id == input_id)?.is_some() {
      return Ok(Some(AdmittedOccurrence::PromptInput));
    }
    let retry_id = format!("{input_id}{}", trigger_retry::RETRY_SUFFIX);
    let facts = features.store.load_all_facts_view_sync(session_id)?;
    let admitted = facts.iter().any(|event| event.get("id").and_then(CompactValue::as_str) == Some(input_id.as_str()));
    let retried = facts.iter().any(|event| event.get("id").and_then(CompactValue::as_str) == Some(retry_id.as_str()))
      || trigger_retry::pending_retry(features, &task.name, session_id)?.is_some();
    return Ok((admitted && !retried).then_some(AdmittedOccurrence::PromptInput));
  }
  if task.steps.is_none() {
    return Ok(None);
  }
  let leaf_id = stable_task_id(Some(session_id), &round_request_id(task, firing));
  let run_id = stable_run_id(&leaf_id, &format!("{}:step:0", firing_ref(task, firing)));
  let Some(run) = features.store.read_run_sync(&leaf_id, &run_id)? else {
    return Ok(None);
  };
  let facts = features.store.load_all_facts(&leaf_id)?;
  if run.pid.is_some() || terminal_outcome(&facts, &run_id)?.is_some() {
    return Ok(Some(AdmittedOccurrence::StepZeroStarted));
  }
  Ok(Some(AdmittedOccurrence::StepZeroUnlaunched { leaf_id, run_id }))
}
