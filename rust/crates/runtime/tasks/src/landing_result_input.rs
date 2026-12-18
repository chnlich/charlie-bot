//! The note that a work run's input starts with when that input is a landing wake.
//!
//! The queued landing command wakes the session with the label `land queue <short sha>`
//! (`land_queue::landing_wake_message`). The wake's input names that label and the finished command, not the landing's
//! result. A work run that receives it is a fix round: it changes the code that the result needs, commits, and ends.
//! Only a review run calls `charliebot land`, and the review run that the server starts for the approved head lands it.

use charliebot_core::event_types;
use charliebot_store::ChatEvent;
use charliebot_store::run_records::RunKind;
use serde_json::Value;

use crate::land_queue::is_landing_wake;

/// The note that a work run whose input holds a landing wake reads before its input.
pub(crate) const WORK_RESULT_NOTE: &str = "This input names the landing command that finished for the task's approved \
head; it does not carry the landing's result. This run is a fix round: change the code only where the landing requires \
it, commit each kept change, and end the run. Do not call `charliebot land` or `charliebot land queue`; the review run \
that the server starts lands the head.";

/// `content`, the prompt of a run of `kind` whose input is `events`, with the work-run note in front of it when the run
/// is a work run and `events` holds a landing wake. Any other run gets `content` unchanged.
pub(crate) fn with_work_note(kind: RunKind, events: &[ChatEvent], content: String) -> String {
  let landing_wake = kind == RunKind::Work && events.iter().any(|event| is_landing_wake_event(&event.to_value()));
  if landing_wake { format!("{WORK_RESULT_NOTE}\n\n{content}") } else { content }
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

  fn trigger_event(content: &str) -> ChatEvent {
    ChatEvent::from(json!({ "type": event_types::SCHEDULED_TRIGGER, "content": content }))
  }

  #[test]
  fn a_landing_wake_gives_a_work_run_the_note_and_nothing_else_does() {
    let landing = trigger_event("[Scheduled trigger fired | completed] land queue 0123456789ab (finished: a)");
    let pr_merge = trigger_event("[Scheduled trigger fired] land queue pr 5530");
    let user = ChatEvent::from(json!({ "type": event_types::USER, "content": "land queue 0123456789ab" }));
    let noted = with_work_note(RunKind::Work, std::slice::from_ref(&landing), "prompt".to_string());
    assert_eq!(noted, format!("{WORK_RESULT_NOTE}\n\nprompt"));
    let review = with_work_note(RunKind::Review, std::slice::from_ref(&landing), "prompt".to_string());
    assert_eq!(review, "prompt");
    let pr = with_work_note(RunKind::Work, &[pr_merge, user], "prompt".to_string());
    assert_eq!(pr, "prompt");
  }
}
