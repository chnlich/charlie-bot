//! The thread reply check of a turn: each thread's newest summons needs a reply in that thread, and a turn that leaves
//! one unanswered gets the no-reply notice there.

use std::sync::Arc;

use charliebot_core::event_types;
use charliebot_services::FeatureContext;
use charliebot_services::turn::{CheckResult, TurnInput};
use charliebot_store::reply_order::Receipt;
use charliebot_tasks::turn_hooks::received_receipts;
use serde_json::Value;

use crate::listener::thread_choice::answers_by_default;

use super::{
  NO_REPLY_NOTICE, ThreadAdapter, ThreadNotice, ThreadPlatform, ThreadReplyError, event_by_id,
  failed_turn_guidance, load_chat_events, no_reply_record, noticed, post_notice, quiet_round,
  replied, reply, session_lock_for, summon_of, summons_by_thread,
};

/// The entry that checks each summon of the turn got a thread reply, on every thread platform.
pub const THREAD_REPLY_ENTRY: &str = "thread-reply";

/// The summonses of the turn that no reply in their own thread answered, and how many threads the turn was summoned
/// from.
fn unanswered_summons(
  platform: &ThreadPlatform,
  turn: &[Value],
) -> anyhow::Result<(Vec<(Receipt, Value)>, usize)> {
  let summons = summons_by_thread(platform, turn, received_receipts(turn)?);
  let threads = summons.len();
  let mut open = Vec::new();
  for (receipt, block) in summons {
    if !replied(platform, &receipt, &block, turn)? {
      open.push((receipt, block));
    }
  }
  Ok((open, threads))
}

/// Whether a summons that got no reply is owed the no-reply notice: not when the gate refused a reply to it (the refusal
/// stays on the session), and not when it ends quietly.
fn owes_notice(
  platform: &ThreadPlatform,
  turn: &[Value],
  receipt: &Receipt,
  block: &Value,
  exit_code: i64,
) -> bool {
  !reply::refused_reply(platform, turn, &summon_of(block, &receipt.input_event_id))
    && !quiet_round::ends_quietly(block, exit_code)
}

fn block_with_messages(
  platform: &ThreadPlatform,
  turn: &[Value],
  open: &[(Receipt, Value)],
  threads: Option<&str>,
) -> CheckResult {
  let mut reason = failed_turn_guidance(platform, threads);
  for (receipt, _) in open {
    if let Some(event) = event_by_id(turn, &receipt.input_event_id)
      && let Some(text) = event["content"].as_str()
    {
      reason.push_str("\n> ");
      reason.push_str(&text.replace('\n', "\n> "));
    }
  }
  CheckResult::Block(reason)
}

/// The `thread-reply` entry for one platform: each thread's newest summons in the turn has a reply in that thread later
/// than its receipt. The first miss blocks with the reason. A miss after that passes with the no-reply notice, except a
/// clean round for another person's summons, which passes quietly. A round that errored is checked too.
pub fn check_thread_reply(
  platform: &ThreadPlatform,
  input: &TurnInput,
) -> anyhow::Result<CheckResult> {
  let (open, threads) = unanswered_summons(platform, &input.turn)?;
  if open.is_empty() {
    return Ok(CheckResult::Pass);
  }
  if input.turn.iter().any(blocked_thread_check) {
    let owed = open
      .iter()
      .any(|(receipt, block)| owes_notice(platform, &input.turn, receipt, block, input.exit_code));
    return Ok(if owed {
      CheckResult::Notice(NO_REPLY_NOTICE.to_string())
    } else {
      CheckResult::Pass
    });
  }
  let unanswered = (threads > 1).then(|| {
    open
      .iter()
      .filter_map(|(_, block)| (platform.listener.thread_of)(block))
      .collect::<Vec<_>>()
      .join(", ")
  });
  Ok(block_with_messages(platform, &input.turn, &open, unanswered.as_deref()))
}

/// `check_thread_reply` for a stored session: a block also states the `--thread` value of each unanswered thread when
/// a reply with no `--thread` would not post into one of them.
pub async fn check_session_reply(
  platform: &ThreadPlatform,
  features: &FeatureContext,
  input: &TurnInput,
) -> anyhow::Result<CheckResult> {
  let result = check_thread_reply(platform, input)?;
  if !matches!(result, CheckResult::Block(_)) {
    return Ok(result);
  }
  let (open, _) = unanswered_summons(platform, &input.turn)?;
  let threads: Vec<String> =
    open.iter().filter_map(|(_, block)| (platform.listener.thread_of)(block)).collect();
  for thread in &threads {
    if !answers_by_default(platform, features, &input.session_id, thread).await? {
      let names = threads.join(", ");
      return Ok(block_with_messages(platform, &input.turn, &open, Some(&names)));
    }
  }
  Ok(result)
}

/// Whether a `turn_hooks` record of the turn holds the `thread-reply` block.
fn blocked_thread_check(event: &Value) -> bool {
  event["type"] == event_types::TURN_HOOKS
    && event["results"].as_array().is_some_and(|results| {
      results
        .iter()
        .any(|result| result["name"] == THREAD_REPLY_ENTRY && result["result"] == "block")
    })
}

/// Shows the no-reply notice `message` in each thread whose summons the turn left unanswered and owes a notice (the
/// run exited `exit_code`): posts it with retry, then records it. A post that fails returns its error, and the checkpoint
/// records that error. A notice already recorded is not posted again. Resolves to `false`, posting nothing, when the turn
/// holds no unanswered summons: no thread holds the notice.
pub async fn show_turn_notice(
  adapter: &Arc<dyn ThreadAdapter>,
  features: &Arc<FeatureContext>,
  session_id: &str,
  turn: &[Value],
  exit_code: i64,
  message: &str,
) -> Result<bool, ThreadReplyError> {
  let platform = adapter.platform();
  let _session_guard = session_lock_for(session_id).lock_owned().await;
  let (open, _) = unanswered_summons(platform, turn).map_err(ThreadReplyError::failure)?;
  let mut shown = false;
  for (receipt, block) in open {
    if !owes_notice(platform, turn, &receipt, &block, exit_code) {
      continue;
    }
    shown = true;
    let summon_id = receipt.input_event_id.clone();
    let chat_events = load_chat_events(features, session_id).await?;
    if noticed(platform, &chat_events, &summon_id) {
      continue;
    }
    let summon = event_by_id(turn, &summon_id).expect("an unanswered summons is in the turn");
    let created_after =
      summon.get("timestamp").and_then(Value::as_str).expect("a summon event has a timestamp");
    let request_id = format!("{}-notice:{summon_id}", platform.name);
    let notice = ThreadNotice {
      text: message,
      content: no_reply_record(platform),
      field_key: platform.notice_key(),
    };
    if !post_notice(
      adapter,
      features,
      session_id,
      &block,
      &summon_id,
      &request_id,
      created_after,
      notice,
    )
    .await?
    {
      return Err(ThreadReplyError::failure(format!(
        "{} refused the no-reply notice",
        platform.display_name
      )));
    }
    let event = format!("{}_reply_notice", platform.name);
    let thread = adapter.log_fields(&block);
    tracing::info!(%event, session = session_id, thread = %thread, summon_id = %summon_id);
  }
  Ok(shown)
}
