//! The turn-end check that tells a manager session its memo is over the size bound. The server never edits the memo: the
//! check blocks the turn with the size, the bound and the action, and the session edits its memo itself.
//!
//! The reason reaches the session as a block, so it is a continuation prompt. A block is recorded in the turn's
//! `turn_hooks` record, and that record is the one the 4-hour rule reads: no stored field keeps the time of a message.

use std::io::ErrorKind;
use std::sync::Arc;

use anyhow::Context;
use charliebot_core::event_types::TURN_HOOKS;
use charliebot_services::turn::{CheckResult, TurnContribution, TurnInput};
use charliebot_services::{FeatureContext, HookError, RuntimeHooks};
use charliebot_store::metadata::{SessionMetadata, TaskProfile, UtcDateTime};
use charliebot_store::{CompactValue, SharedChatEvent, layout};
use futures_util::future::BoxFuture;
use serde_json::Value;
use time::Duration;

/// The turn-end check name that `hooks/turn_end.json` lists for this check.
pub const TURN_END_CHECK: &str = "memo-size";
/// The size, in bytes, that a manager session's memo may not exceed.
pub const MEMO_BOUND_BYTES: u64 = 20_000;
/// The size, in bytes, that the message asks an over-bound memo to come down to, so that later entries fit.
const MEMO_TARGET_BYTES: u64 = 12_000;
/// The age of a session's last memo message at which the next one is due, while its memo stays over the bound.
const NOTICE_INTERVAL: Duration = Duration::hours(4);

/// Registers the memo-size check as a turn contribution. The tasks package and the recovery test stack register it here.
pub fn register(hooks: &mut RuntimeHooks) -> Result<(), HookError> {
  hooks.turn_contribution("memo_size", Arc::new(MemoSizeTurn))
}

/// The contribution that answers `memo-size` for manager sessions. A worker session keeps no memo under this check.
pub struct MemoSizeTurn;

impl TurnContribution for MemoSizeTurn {
  fn applies_to_turn(
    &self,
    _features: &FeatureContext,
    meta: &SessionMetadata,
  ) -> anyhow::Result<bool> {
    Ok(meta.profile == TaskProfile::Manager)
  }

  fn turn_end_check_names(&self) -> &'static [&'static str] {
    &[TURN_END_CHECK]
  }

  fn run_turn_end_check<'a>(
    &'a self,
    name: &'a str,
    features: &'a Arc<FeatureContext>,
    input: &'a TurnInput,
  ) -> BoxFuture<'a, anyhow::Result<CheckResult>> {
    Box::pin(async move {
      match name {
        TURN_END_CHECK => check_memo(features, input).await,
        other => {
          anyhow::bail!("the memo-size contribution answers no turn-end check named {other}")
        }
      }
    })
  }
}

/// Blocks the turn when the session's memo is over the bound and no memo message was sent within the last 4 hours. A turn
/// whose exit is not judged passes: a failed run gets no handback, and the next judged turn end checks the memo again.
async fn check_memo(features: &FeatureContext, input: &TurnInput) -> anyhow::Result<CheckResult> {
  if !input.exit_is_judged() {
    return Ok(CheckResult::Pass);
  }
  let memo = layout::memo_path(&features.store.session_dir(&input.session_id));
  let bytes = match std::fs::metadata(&memo) {
    Ok(metadata) => metadata.len(),
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(CheckResult::Pass),
    Err(error) => {
      return Err(error).with_context(|| format!("read the size of {}", memo.display()));
    }
  };
  if !over_bound(bytes) {
    return Ok(CheckResult::Pass);
  }
  let events = features.store.load_chat_events_shared_sync(&input.session_id)?;
  let last_sent = last_notice_time(events.as_slice())?;
  if notice_due(last_sent, UtcDateTime::now()) {
    Ok(CheckResult::Block(handback_reason(bytes)))
  } else {
    Ok(CheckResult::Pass)
  }
}

/// Whether a memo of `bytes` is over the bound.
fn over_bound(bytes: u64) -> bool {
  bytes > MEMO_BOUND_BYTES
}

/// Whether a memo message is due at `now`: none was sent before, or the last one is `NOTICE_INTERVAL` old or older.
fn notice_due(last_sent: Option<UtcDateTime>, now: UtcDateTime) -> bool {
  last_sent.is_none_or(|at| now.into_inner() - at.into_inner() >= NOTICE_INTERVAL)
}

/// The time of the session's newest memo message: the stamp of the newest `turn_hooks` record whose memo check blocked.
fn last_notice_time(events: &[SharedChatEvent]) -> anyhow::Result<Option<UtcDateTime>> {
  for event in events.iter().rev() {
    if event.get("type").and_then(CompactValue::as_str) != Some(TURN_HOOKS) {
      continue;
    }
    let record = event.to_value();
    if is_memo_block_record(&record) {
      let stamp =
        record["timestamp"].as_str().context("a turn_hooks record carries its timestamp")?;
      return Ok(Some(
        UtcDateTime::parse(stamp).with_context(|| format!("parse timestamp {stamp}"))?,
      ));
    }
  }
  Ok(None)
}

/// Whether `record` is a `turn_hooks` record whose memo-size entry blocked.
fn is_memo_block_record(record: &Value) -> bool {
  record["results"]
    .as_array()
    .into_iter()
    .flatten()
    .any(|result| result["name"] == TURN_END_CHECK && result["result"] == "block")
}

/// The reason that blocks the turn: the memo's size, the bound, and the action.
fn handback_reason(bytes: u64) -> String {
  format!(
    "Your session memo {memo} is {bytes} bytes, over the bound of {MEMO_BOUND_BYTES} bytes. \
     In one edit, bring it to about {MEMO_TARGET_BYTES} bytes. Text in force that leaves {memo} \
     goes to a topic file beside it, and {memo} keeps one line naming its subject and that file; \
     only text no longer in force, such as replaced entries and finished work, goes to an archive \
     file. An agreement of the user stays in force until the user changes it, and an option the \
     user closed or refused is such an agreement. Agreements and open items keep their setter, \
     source event and next step wherever they sit, and {memo} may stay larger when what must stay \
     needs it.",
    memo = layout::MEMO_FILE_NAME,
  )
}

#[cfg(test)]
mod tests;
