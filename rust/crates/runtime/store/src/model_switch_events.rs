//! The history events that may record a model switch of a session's main conversation, as the fact fold keeps them.
//! Whether one changes the model depends on the `backends` config, so the fold keeps the candidates and a reader
//! decides. One event per pair of names is kept, so a pool that keeps rotating its logins cannot push an older model
//! switch out, and the list stays as small as the set of pairs.

use charliebot_core::event_types;

use crate::compact::CompactValue;
use crate::event_types::SharedChatEvent;

/// Keeps `event` as the newest candidate for its pair. A subagent's notice and a notice that names no models record no
/// switch of the main conversation.
pub(crate) fn record(candidates: &mut Vec<SharedChatEvent>, event: &SharedChatEvent) {
  let Some(pair) = pair_of(event) else { return };
  candidates.retain(|kept| pair_of(kept).as_ref() != Some(&pair));
  candidates.push(event.clone());
}

/// The names the event switches between: the options of a `quota_failover`, or the models of a notice.
fn pair_of(event: &SharedChatEvent) -> Option<(bool, String, String)> {
  let text =
    |key: &str| event.get(key).and_then(CompactValue::as_str).filter(|value| !value.is_empty());
  if text("type") == Some(event_types::QUOTA_FAILOVER) {
    return Some((true, text("from")?.to_string(), text("to")?.to_string()));
  }
  if event.get(event_types::FALLBACK_NOTICE_SUBAGENT).and_then(CompactValue::as_bool) == Some(true)
  {
    return None;
  }
  let served = event.get(event_types::SERVED_MODELS).and_then(CompactValue::as_array)?;
  let served = served.iter().filter_map(CompactValue::as_str).collect::<Vec<_>>().join(", ");
  if served.is_empty() {
    return None;
  }
  Some((false, text(event_types::CONFIGURED_MODEL)?.to_string(), served))
}
