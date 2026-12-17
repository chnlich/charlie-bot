//! The user messages that Chao sent to a worker, placed into its transcript by send time.

use std::collections::VecDeque;

use charliebot_core::event_types;
use charliebot_store::metadata::UtcDateTime;
use charliebot_store::{CompactValue, SharedChatEvent, StoreError, StoreResult};

/// The worker's user messages in send order, each with its send time, until the transcript takes them.
pub(super) struct UserMessages {
  pending: VecDeque<(UtcDateTime, SharedChatEvent)>,
}

impl UserMessages {
  /// Collects the user messages among the session's facts, earliest first.
  pub(super) fn from_facts(facts: &[SharedChatEvent]) -> StoreResult<Self> {
    let mut sent = Vec::new();
    for event in facts {
      if event.get("type").and_then(CompactValue::as_str) != Some(event_types::USER) {
        continue;
      }
      let stamp = event
        .get("timestamp")
        .and_then(CompactValue::as_str)
        .ok_or_else(|| StoreError::new("a user message has no timestamp"))?;
      let sent_at = UtcDateTime::parse(stamp).map_err(|error| {
        StoreError::new(format!("user message timestamp {stamp} does not parse: {error}"))
      })?;
      sent.push((sent_at, event.clone()));
    }
    sent.sort_by_key(|(sent_at, _)| *sent_at);
    Ok(Self { pending: sent.into() })
  }

  /// Takes the messages sent before a run that started at `run_at`. The run's end stands in for its start when it
  /// never started; a run with no time yet is queued, so every message sent so far precedes it. A message sent
  /// during a run lands after that run's events and before the next run's block.
  pub(super) fn take_before(&mut self, run_at: Option<UtcDateTime>) -> Vec<SharedChatEvent> {
    let mut taken = Vec::new();
    while let Some((sent_at, event)) = self.pending.pop_front() {
      if run_at.is_some_and(|run_at| sent_at >= run_at) {
        self.pending.push_front((sent_at, event));
        break;
      }
      taken.push(event);
    }
    taken
  }
}
