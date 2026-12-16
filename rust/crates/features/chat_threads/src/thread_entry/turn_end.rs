//! The turn's end for the summon acks: each summon the ending turn received closes its 👀 here, whether or not a reply was
//! posted. The one path every platform shares; each adapter supplies only its `remove_ack`.

use std::collections::HashSet;
use std::sync::Arc;

use charliebot_services::FeatureContext;
use charliebot_tasks::session_turn;
use charliebot_tasks::turn_hooks::received_receipts;

use super::ack_clear;
use crate::thread_base::ThreadAdapter;

/// Clear the ack of every summon the ending turn received (`after_turn_end`). A turn's end settles its summons: a reply,
/// a no-reply notice, a failed turn, and a reply posted outside the reply command all end here. The turn's inputs are the
/// events after the last `master_done`, so the caller runs this before that event is written. A block without the
/// platform's mention key names no summon, and has no ack to clear.
pub fn clear_turn_acks(
  adapter: &Arc<dyn ThreadAdapter>,
  features: &FeatureContext,
  session_id: &str,
) -> anyhow::Result<()> {
  let platform = adapter.platform();
  let turn = session_turn::current_turn(features, session_id)?;
  let received: HashSet<String> =
    received_receipts(&turn)?.into_iter().map(|receipt| receipt.input_event_id).collect();
  let mut cleared: HashSet<String> = HashSet::new();
  for event in &turn {
    let Some(id) = event["id"].as_str() else { continue };
    if !received.contains(id) {
      continue;
    }
    let Some(block) = event.get(platform.name).filter(|block| block.is_object()) else { continue };
    let Some(mention) = block.get(platform.mention_key).and_then(|mention| mention.as_str()) else {
      continue;
    };
    if cleared.insert(mention.to_string()) {
      ack_clear(adapter, block, session_id);
    }
  }
  Ok(())
}
