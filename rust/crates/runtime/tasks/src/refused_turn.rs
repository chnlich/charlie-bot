//! The notices a child manager's parent gets for two run ends that the run-error notice of plan 1 does not cover.
//!
//! E: a manager turn that never launched its process (`started_at` is empty) and ended on a quota handoff. The handoff
//! reports it here before its own early returns.
//! F: a resumed manager turn that ended on an upstream error, and a resumed pool turn whose pool is exhausted. A
//! failover to the next pool member sends nothing, because the same inputs run on that member.
//! Both send the run's run-error notice, so a run admits at most one notice to its parent.

use anyhow::Context;
use charliebot_core::event_types;
use charliebot_registry::context::FeatureContext;
use charliebot_store::ChatEvent;
use charliebot_store::compact::CompactValue;
use charliebot_store::control_events::{self, ACTOR_FIELD};
use charliebot_store::metadata::TaskProfile;
use charliebot_store::run_records::RunRecord;

use crate::completion::{RUN_NOT_RERUN_CLOSING, TRIGGER_RETRY_CLOSING};
use crate::initiator_notice;

/// How many characters of a consumed input's text the notice quotes.
const QUOTED_INPUT_CHARS: usize = 500;

/// The facts of the inputs that `run` claimed, in the run's order. A claimed input that the session does not hold is an
/// error, because the notice would then name an input it cannot quote.
pub(crate) fn claimed_inputs(
  features: &FeatureContext,
  session_id: &str,
  run: &RunRecord,
) -> anyhow::Result<Vec<ChatEvent>> {
  let facts = features.store.load_all_facts(session_id)?;
  run
    .input_event_ids
    .iter()
    .map(|input| {
      facts
        .iter()
        .find(|event| event.get("id").and_then(CompactValue::as_str) == Some(input.as_str()))
        .cloned()
        .with_context(|| format!("run {} claims input {input}, which session {session_id} does not hold", run.id))
    })
    .collect()
}

/// E: tell the parent of a manager turn that ended on a quota handoff before its process launched. A launched run keeps
/// its own notice: plan 1's on a live end, F's on a resumed end.
pub(crate) async fn notify_unstarted_turn(
  features: &FeatureContext,
  session_id: &str,
  run: &RunRecord,
  error: &str,
  inputs: &[ChatEvent],
) -> anyhow::Result<()> {
  if run.started_at.is_some() {
    return Ok(());
  }
  let meta = features.store.load_task_meta(session_id).await?;
  if meta.profile != TaskProfile::Manager {
    return Ok(());
  }
  send(features, session_id, &run.id, error, inputs, closing(true, inputs), "e").await
}

/// F: tell the parent of a resumed manager turn that ended on an upstream error. The resume path calls it after the
/// turn's unread mark, except for a pool member's end, which the failover decides. `handed_off` says that the end also
/// goes to the quota handoff, so a claimed scheduled trigger belongs to its cron owner.
pub(crate) async fn notify_resumed_turn(
  features: &FeatureContext,
  session_id: &str,
  run_id: &str,
  error: &str,
  handed_off: bool,
) -> anyhow::Result<()> {
  let run = features
    .store
    .read_run_sync(session_id, run_id)?
    .with_context(|| format!("run {run_id} does not exist in session {session_id}"))?;
  let inputs = claimed_inputs(features, session_id, &run)?;
  send(features, session_id, run_id, error, &inputs, closing(handed_off, &inputs), "f").await
}

/// The closing line: a turn that handed off with a claimed scheduled trigger leaves it to the cron owner's retry.
fn closing(handed_off: bool, inputs: &[ChatEvent]) -> &'static str {
  let has_trigger =
    inputs.iter().any(|event| event.get("type").and_then(CompactValue::as_str) == Some(event_types::SCHEDULED_TRIGGER));
  if handed_off && has_trigger { TRIGGER_RETRY_CLOSING } else { RUN_NOT_RERUN_CLOSING }
}

/// Send the run-error notice to the session's parent. A root session has no one to tell, so it renders nothing. A
/// notice this call admits logs one `refused_turn_notice` line; `part` names the notice's end, `e` or `f`.
async fn send(
  features: &FeatureContext,
  session_id: &str,
  run_id: &str,
  error: &str,
  inputs: &[ChatEvent],
  closing: &str,
  part: &str,
) -> anyhow::Result<()> {
  if features.store.load_task_meta(session_id).await?.task_parent_id.is_none() {
    return Ok(());
  }
  let lines = inputs.iter().map(consumed_line).collect::<anyhow::Result<Vec<_>>>()?;
  let notice_id = control_events::stable_run_error_notice_id(session_id, run_id);
  initiator_notice::notify_run_error(features, session_id, run_id, error, &lines, closing, |parent_id| {
    tracing::info!(
      target: "charliebot_tasks",
      session_id = %session_id,
      parent_id = %parent_id,
      run_id = %run_id,
      notice_id = %notice_id,
      part = %part,
      "refused_turn_notice"
    );
  })
  .await?;
  Ok(())
}

/// One line for a consumed input: its type, its id, its sender, and the start of its text.
fn consumed_line(event: &ChatEvent) -> anyhow::Result<String> {
  let field = |key: &str| event.get(key).and_then(CompactValue::as_str);
  let kind = field("type").context("a consumed input has no type")?;
  let id = field("id").context("a consumed input has no id")?;
  let (sender_name, sender_id) = match field(event_types::FROM_SESSION) {
    Some(session) => {
      let name = field(event_types::FROM_SESSION_NAME).context("a consumed input from a session has no sender name")?;
      (name, session)
    }
    None => {
      let actor = field(ACTOR_FIELD).context("a consumed input has no sender")?;
      (actor, actor)
    }
  };
  let text = field("content").context("a consumed input has no content")?;
  let quoted: String = text.chars().take(QUOTED_INPUT_CHARS).collect();
  Ok(format!("- {kind} {id} from {sender_name} ({sender_id}): {quoted}"))
}
