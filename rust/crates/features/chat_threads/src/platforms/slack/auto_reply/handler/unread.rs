//! A burst that Slack would not let the run read. The run does not try it again, and after an hour the operator gets one
//! row for it. The burst is unknown, so the search's trigger messages stand for it.

use anyhow::{Context, Result};
use charliebot_core::auto_reply_row::RowReason;
use serde_json::Value;

use super::super::burst::{MessageGone, run_of};
use super::super::message;
use super::super::ts::SlackTs;
use super::asker::display_name;
use super::context::Run;
use super::guard;
use super::log::{self, SkippedRow};
use super::place;
use super::policy::{IGNORE_AFTER_SECS, NO_REPLY_ROW_AFTER_SECS};

/// The row of a burst that Slack would not let the run read for an hour. The row takes the trigger message's channel,
/// record time, asker and text, and covers the burst's triggers. A read error within the hour, or for a burst outside
/// the window, ends the burst for this run, and the next run tries it again.
pub(super) async fn row(
  run: &Run<'_>,
  trigger: &Value,
  channel: &str,
  trigger_ts: SlackTs,
  error: anyhow::Error,
) -> Result<Option<String>> {
  // A gone message says nothing about the other triggers, so each of them is still read.
  let triggers = if error.is::<MessageGone>() {
    vec![trigger_ts]
  } else {
    burst_triggers(run.triggers, trigger, channel)?
  };
  run.mark_handled(channel, triggers.iter().copied());
  let last = *triggers.last().context("a burst holds its own trigger")?;
  if !(NO_REPLY_ROW_AFTER_SECS..=IGNORE_AFTER_SECS).contains(&run.age_now(last)?) {
    return Err(error);
  }
  let Some(_claim) = guard::claim(run.session, channel, last) else {
    return Ok(None);
  };
  let ts = message::search_reference(channel, trigger)?.thread_ts.unwrap_or(trigger_ts);
  let user = message::user(trigger).context("Slack message names no user")?;
  let place = place::of(&run.pipeline.slack().channel(channel).await?)?;
  // Read after the last Slack call: another run may have written a record while this one waited.
  let log = log::read(run.features, run.session)?;
  if log.covering(channel, trigger_ts).is_some() {
    return Ok(None);
  }
  let covered: Vec<SlackTs> =
    triggers.into_iter().filter(|ts| log.covering(channel, *ts).is_none()).collect();
  let text = message::text(trigger)?;
  // The user object the row names its asker by tells a bot user: another app's bot post reaches the unread row the
  // same way when its search hit carries no bot fields, and gets no row.
  let profile = run.pipeline.slack().user(user).await?;
  if profile.get("is_bot").and_then(Value::as_bool) == Some(true) {
    return Ok(None);
  }
  tracing::warn!(
    event = "slack_auto_reply_no_reply_row",
    channel = %channel,
    error = %format!("{error:#}"),
    "the burst could not be read for an hour; the operator gets a row"
  );
  let asker = &display_name(user, &profile)?;
  let reason = RowReason::Undecided;
  let row = SkippedRow { channel, ts, asker, text, place, reason, covered: &covered };
  log::write_skipped(run.features, run.session, row).await?;
  Ok(Some(format!("{channel} {ts}: no reply could be written")))
}

/// The times of the triggers that belong to `trigger`'s burst, in time order, as far as search matches show it: the same
/// asker's messages in the same channel, each within the burst's pause of the next. A reply belongs to its thread, and a
/// reply to one of the asker's own top-level triggers belongs to the top level.
fn burst_triggers(triggers: &[Value], trigger: &Value, channel: &str) -> Result<Vec<SlackTs>> {
  let user = message::user(trigger);
  let mut own = Vec::new();
  for hit in triggers {
    if message::channel_id(hit) == Some(channel) && message::user(hit) == user {
      own.push((message::ts(hit)?, message::permalink_thread(hit)?));
    }
  }
  own.sort();
  let top: Vec<SlackTs> =
    own.iter().filter(|(_, root)| root.is_none()).map(|(ts, _)| *ts).collect();
  let place = |root: Option<SlackTs>| root.filter(|root| !top.contains(root));
  let at = message::ts(trigger)?;
  let here = place(message::permalink_thread(trigger)?);
  let times: Vec<SlackTs> =
    own.iter().filter(|(_, root)| place(*root) == here).map(|(ts, _)| *ts).collect();
  Ok(run_of(&times, at).context("the trigger is not among the triggers")?.to_vec())
}
