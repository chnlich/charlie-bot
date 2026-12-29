//! The note that a run's input starts with when that input is a landing wake.
//!
//! The queued landing command wakes the session with the label `land queue <short sha>`
//! (`land_queue::landing_wake_message`). The wake's input names that label and the finished command, not the landing's
//! result. A work run that receives it is a fix round: it changes the code that the result needs, commits, and ends.
//! A review run that receives it while the task's landing record is landed reports that landing, which the record
//! holds. Only a review run calls `charliebot land`, and the review run that the server starts for the approved head
//! lands it.

use charliebot_core::event_types;
use charliebot_store::ChatEvent;
use charliebot_store::run_records::RunKind;
use serde_json::Value;

use crate::land::{LandingRecord, STATE_LANDED, STATE_LANDED_NO_CI};
use crate::land_queue::is_landing_wake;

/// The note that a work run whose input holds a landing wake reads before its input.
pub(crate) const WORK_RESULT_NOTE: &str = "This input names the landing command that finished for the task's approved \
head; it does not carry the landing's result. This run is a fix round: change the code only where the landing requires \
it, commit each kept change, and end the run. Do not call `charliebot land` or `charliebot land queue`; the review run \
that the server starts lands the head.";

/// The note that a review run whose input holds a landing wake reads when the task's landing record is landed. The
/// landing is this task's own, so the review reports it and the overlap check does not decide it.
fn landed_result_note(record: &LandingRecord) -> String {
  format!(
    "The landing command that this wake names has finished. The task's landing record is `{}` at `{}`: this task \
landed that commit on main. Report the landing as landed at that sha. The overlap check does not apply to it. Do not \
call `charliebot land` or `charliebot land queue`.",
    record.state, record.sha
  )
}

/// The note that a run of `kind` reads before its input when `events` holds a landing wake, or `None` otherwise. A work
/// run gets the work-run note. A review run gets the landed note only when `record` is landed.
pub(crate) fn landing_note(
  kind: RunKind,
  events: &[ChatEvent],
  record: Option<&LandingRecord>,
) -> Option<String> {
  if !events.iter().any(|event| is_landing_wake_event(&event.to_value())) {
    return None;
  }
  match kind {
    RunKind::Work => Some(WORK_RESULT_NOTE.to_string()),
    RunKind::Review => record
      .filter(|record| matches!(record.state.as_str(), STATE_LANDED | STATE_LANDED_NO_CI))
      .map(landed_result_note),
    _ => None,
  }
}

/// `content`, the prompt of a run of `kind` whose input is `events`, with the run's landing note in front of it when it
/// has one. Any other run gets `content` unchanged.
pub(crate) fn with_landing_note(
  kind: RunKind,
  events: &[ChatEvent],
  record: Option<&LandingRecord>,
  content: String,
) -> String {
  match landing_note(kind, events, record) {
    Some(note) => format!("{note}\n\n{content}"),
    None => content,
  }
}

/// Whether `value` is a scheduled trigger whose label, the text after the `[Scheduled trigger fired ...]` header, is a
/// landing wake.
fn is_landing_wake_event(value: &Value) -> bool {
  value["type"] == event_types::SCHEDULED_TRIGGER
    && value["content"]
      .as_str()
      .and_then(|content| content.split_once("] "))
      .is_some_and(|(_, label)| is_landing_wake(label))
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::*;

  const SHA: &str = "a9b8aa99f2e0976270a6966aad5f2a8c397e71a6";

  fn trigger_event(content: &str) -> ChatEvent {
    ChatEvent::from(json!({ "type": event_types::SCHEDULED_TRIGGER, "content": content }))
  }

  fn record(state: &str) -> LandingRecord {
    LandingRecord {
      approved_sha: None,
      state: state.to_string(),
      repo: "synthetic/synthetic".to_string(),
      base: "main".to_string(),
      sha: SHA.to_string(),
      pr_url: None,
      checks: Vec::new(),
      head_pushed_at: None,
      pushed_at: None,
      rebase_retries: 0,
      queue_ref: None,
      base_before: None,
      fix_rounds: 0,
      conflict_rounds: 0,
      prior_write: None,
      new_failures: None,
      screenshot_check: None,
      error: None,
    }
  }

  #[test]
  fn a_landing_wake_gives_a_work_run_the_note_and_nothing_else_does() {
    let landing =
      trigger_event("[Scheduled trigger fired | completed] land queue 0123456789ab (finished: a)");
    let pr_merge = trigger_event("[Scheduled trigger fired] land queue pr 5530");
    let user =
      ChatEvent::from(json!({ "type": event_types::USER, "content": "land queue 0123456789ab" }));
    let noted =
      with_landing_note(RunKind::Work, std::slice::from_ref(&landing), None, "prompt".to_string());
    assert_eq!(noted, format!("{WORK_RESULT_NOTE}\n\nprompt"));
    let review = with_landing_note(
      RunKind::Review,
      std::slice::from_ref(&landing),
      None,
      "prompt".to_string(),
    );
    assert_eq!(review, "prompt");
    let pr = with_landing_note(RunKind::Work, &[pr_merge, user], None, "prompt".to_string());
    assert_eq!(pr, "prompt");
  }

  #[test]
  fn a_review_woken_by_a_landed_record_is_told_its_state_and_sha() {
    let landing =
      trigger_event("[Scheduled trigger fired | completed] land queue 0123456789ab (finished: a)");
    let events = std::slice::from_ref(&landing);
    let landed =
      with_landing_note(RunKind::Review, events, Some(&record(STATE_LANDED)), "prompt".to_string());
    assert!(
      landed.contains(SHA) && landed.contains(STATE_LANDED) && landed.ends_with("\n\nprompt"),
      "{landed}"
    );
    let queued = with_landing_note(
      RunKind::Review,
      events,
      Some(&record("review-needed")),
      "prompt".to_string(),
    );
    assert_eq!(queued, "prompt");
  }
}
