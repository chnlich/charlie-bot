//! The facts a worker's transcript places between its run blocks by time: the user messages Chao sent and the pool
//! switches that changed the model.

use std::collections::VecDeque;

use charliebot_core::config::BackendsConfig;
use charliebot_core::event_types;
use charliebot_store::aggregator::is_model_switch;
use charliebot_store::metadata::UtcDateTime;
use charliebot_store::{CompactValue, SharedChatEvent, StoreError, StoreResult};

/// The worker's placed facts in time order, each with its stamp, until the transcript takes them.
pub(super) struct PlacedFacts {
  pending: VecDeque<(UtcDateTime, SharedChatEvent)>,
}

impl PlacedFacts {
  /// Collects the facts among the session's stored events that the transcript places, earliest first: every user
  /// message, and every `quota_failover` whose options change the model — the same rule the fallback notice uses.
  /// A placed fact without a readable timestamp fails the build.
  pub(super) fn from_facts(
    facts: &[SharedChatEvent],
    backends: &BackendsConfig,
  ) -> StoreResult<Self> {
    let mut placed = Vec::new();
    for event in facts {
      let kind = match event.get("type").and_then(CompactValue::as_str) {
        Some(event_types::USER) => "user message",
        Some(event_types::QUOTA_FAILOVER)
          if is_model_switch(
            backends,
            event.get("from").and_then(CompactValue::as_str).unwrap_or_default(),
            event.get("to").and_then(CompactValue::as_str).unwrap_or_default(),
          ) =>
        {
          "quota failover"
        }
        _ => continue,
      };
      let stamp = event
        .get("timestamp")
        .and_then(CompactValue::as_str)
        .ok_or_else(|| StoreError::new(format!("a {kind} has no timestamp")))?;
      let at = UtcDateTime::parse(stamp).map_err(|error| {
        StoreError::new(format!("{kind} timestamp {stamp} does not parse: {error}"))
      })?;
      placed.push((at, event.clone()));
    }
    placed.sort_by_key(|(at, _)| *at);
    Ok(Self { pending: placed.into() })
  }

  /// Takes the facts stamped before a run that started at `run_at`. The run's end stands in for its start when it
  /// never started; a run with no time yet is queued, so every fact stamped so far precedes it. A fact stamped
  /// during a run lands after that run's events and before the next run's block.
  pub(super) fn take_before(&mut self, run_at: Option<UtcDateTime>) -> Vec<SharedChatEvent> {
    let mut taken = Vec::new();
    while let Some((at, event)) = self.pending.pop_front() {
      if run_at.is_some_and(|run_at| at >= run_at) {
        self.pending.push_front((at, event));
        break;
      }
      taken.push(event);
    }
    taken
  }
}
