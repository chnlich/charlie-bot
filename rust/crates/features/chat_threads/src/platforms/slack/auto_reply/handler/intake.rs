//! One trigger's burst: whether it is due, its decision, and what the run writes for it. A decided burst's draft goes out
//! by itself up to an hour after the burst's last message, when the checks hold; a record is never decided twice, and a
//! trigger that a record covers is not read.

use anyhow::{Context, Result, anyhow, bail};
use charliebot_core::auto_reply_row::RowReason;
use charliebot_core::reply_to::{Kind as ReplyKind, Place, ReplyTo};
use charliebot_services::draft::{NewDraft, Origin, SendOutcome};
use charliebot_store::control_events::ACTOR_SYSTEM;
use serde_json::{Value, json};
use tokio::time::{Duration, timeout};

use super::super::burst::{MessageGone, WAIT_SECS};
use super::super::burst_read::{self, Burst};
use super::super::decision::{Decision, Kind, SkipReason};
use super::super::fixed_text::{self, Language};
use super::super::message;
use super::super::operator_answer;
use super::super::pipeline::{Decided, Timing};
use super::super::ts::SlackTs;
use super::context::Run;
use super::gate::{self, AutoSend};
use super::guard;
use super::log::{self, Key, Log, Outcome, Record, SkippedRow};
use super::place;
use super::policy::{
  IGNORE_AFTER_SECS, INTERIM_AFTER_SECS, NO_REPLY_ROW_AFTER_SECS, SEND_WITHIN_SECS,
};
use super::posts;

/// The news a trigger's burst adds to the run, or None when the run leaves the burst alone. `known` is the session log as
/// the run began; a record it holds is never lost, so a skip made on it is safe.
pub async fn decide_trigger(run: &Run<'_>, known: &Log, trigger: &Value) -> Result<Option<String>> {
  let trigger_ts = message::ts(trigger)?;
  if run.now.secs_since(trigger_ts) < WAIT_SECS || run.age_now(trigger_ts)? > IGNORE_AFTER_SECS {
    return Ok(None);
  }
  // A bot's post is no question. The search hit names its author, so the trigger costs no read.
  if message::is_bot(trigger) {
    return Ok(None);
  }
  let channel = trigger
    .pointer("/channel/id")
    .and_then(Value::as_str)
    .context("Slack message names no channel id")?;
  if let Some(record) = known.covering(channel, trigger_ts) {
    return covered_retry(run, known, record).await;
  }
  let reference = message::search_reference(channel, trigger)?;
  let burst = match burst_read::read_settled(run.pipeline.slack(), &reference, run.now).await {
    Ok(Some(burst)) => burst,
    Ok(None) => return Ok(None),
    Err(error) => return unread_row(run, trigger, channel, trigger_ts, error).await,
  };
  let age = run.now.secs_since(burst.last.ts);
  if !(WAIT_SECS..=IGNORE_AFTER_SECS).contains(&age) {
    return Ok(None);
  }
  let Some(_claim) = guard::claim(run.session, &burst.channel, burst.last.ts) else {
    return Ok(None);
  };
  let log = log::read(run.features, run.session)?;
  // A burst whose last message a record covers was decided by that record: only its unsent draft may still go out.
  if let Some(record) = log.covering(&burst.channel, burst.last.ts) {
    return retry_unsent(run, &log, record, burst.last.ts).await;
  }
  match decide_and_write(run, &burst).await {
    Ok(line) => Ok(line),
    Err(error) => {
      if run.age_now(burst.last.ts)? >= NO_REPLY_ROW_AFTER_SECS {
        tracing::warn!(
          event = "slack_auto_reply_no_reply_row",
          channel = %burst.channel,
          error = %format!("{error:#}"),
          "no decision in an hour; the operator gets a row"
        );
        return no_reply_row(run, &burst).await.map(Some);
      }
      Err(error)
    }
  }
}

/// A trigger that a record covers is decided already, and gets no read. The one exception is an unsent draft that the
/// run may still send by itself: its place must allow automatic sends, the operator must not have answered its row, the
/// draft must not be held for good, and the day's cap must have room. `retry_unsent` then checks the send window, and
/// only that send reads Slack. An answered row, a held draft or a row the cap holds has nothing left to decide, so no run
/// reads its conversation for it.
async fn covered_retry(run: &Run<'_>, log: &Log, record: &Record) -> Result<Option<String>> {
  let key = record.key();
  if !matches!(record.outcome, Outcome::Draft { .. })
    || !gate::automatic_allowed(run, record.place)?
    || log.is_seen(&key)
    || log.is_held(&key)
    || gate::cap_reached(run, &record.channel).await?
  {
    return Ok(None);
  }
  retry_unsent(run, log, record, record.last()).await
}

/// The key of a burst's marks: its channel and its last message's time, which no other burst has, even in the same
/// thread.
fn record_key(burst: &Burst) -> Key {
  (burst.channel.clone(), burst.last.ts)
}

/// A burst's record time: the thread parent's time for a burst that ends in a thread, else its last message's.
fn record_ts(burst: &Burst) -> SlackTs {
  burst.last.thread_ts.unwrap_or(burst.last.ts)
}

/// A decided burst whose draft was not sent is sent again as it is, while the burst is under an hour old. The send path
/// checks Slack first, so a draft that Slack already holds is recorded as sent even while automatic sends are off.
async fn retry_unsent(
  run: &Run<'_>,
  log: &Log,
  record: &Record,
  burst_last: SlackTs,
) -> Result<Option<String>> {
  let Outcome::Draft { draft_id, .. } = &record.outcome else {
    return Ok(None);
  };
  if log.is_sent(draft_id) || run.age_now(burst_last)? > SEND_WITHIN_SECS {
    return Ok(None);
  }
  let outcome = send(run, draft_id, &record.key()).await?;
  Ok(match outcome {
    SendOutcome::Sent(_) => Some(format!("{} {}: sent", record.channel, record.ts)),
    SendOutcome::Held(held) => {
      let reason = held.reason;
      tracing::info!(event = "slack_auto_reply_held", channel = %record.channel, %reason, "the draft stays for the operator");
      None
    }
  })
}

async fn decide_and_write(run: &Run<'_>, burst: &Burst) -> Result<Option<String>> {
  let slack = run.pipeline.slack();
  let place = place::of(&slack.channel(&burst.channel).await?)?;
  if answered(run, burst, burst).await? {
    return answered_row(run, burst, place).await.map(Some);
  }
  let language = fixed_text::language_of(&burst.text()?);
  let Some(decided) = decide_with_interim(run, burst, place, language).await? else {
    bail!("the burst's last message {} is a bot's post", burst.last.ts);
  };
  let Decided { burst: read_again, decision } = decided;
  if read_again.last.ts != burst.last.ts {
    bail!("the burst moved between its reads: it now ends at {}", read_again.last.ts);
  }
  // The operator may have answered while the decision ran; such a burst gets neither a draft nor a record. An emoji
  // shows only in a new read of the burst. A burst whose message is gone by now gets neither too.
  let fresh = match burst_read::read(slack, &burst.last, run.now).await {
    Err(error) if error.is::<MessageGone>() => None,
    read => read?,
  };
  let Some(fresh) = fresh else {
    return Ok(None);
  };
  if answered(run, burst, &fresh).await? {
    return Ok(None);
  }
  match decision.reply.clone() {
    Some(reply) => register_and_send(run, burst, place, &decision, reply).await.map(Some),
    None => skipped_row(run, burst, place, &decision).await.map(Some),
  }
}

/// Whether the operator has answered `burst`, by a post after it or by an emoji on a message of `read`, the newest read
/// of the burst.
async fn answered(run: &Run<'_>, burst: &Burst, read: &Burst) -> Result<bool> {
  let operator = run.pipeline.operator_id();
  Ok(
    operator_answer::reacted(operator, read)?
      || operator_answer::first_answer(run.pipeline.slack(), operator, burst).await?.is_some(),
  )
}

/// The decision of a burst. Within an hour of the burst's last message, the interim sentence goes out once when the
/// decision is not ready by the interim time, and the decision is waited for in full.
async fn decide_with_interim(
  run: &Run<'_>,
  burst: &Burst,
  place: Place,
  language: Language,
) -> Result<Option<Decided>> {
  let pending = run.pipeline.decide(&burst.last, run.now, Timing::Live);
  tokio::pin!(pending);
  let age = run.age_now(burst.last.ts)?;
  if age >= SEND_WITHIN_SECS {
    return pending.await;
  }
  let wait = u64::try_from((INTERIM_AFTER_SECS - age).max(0))?;
  match timeout(Duration::from_secs(wait), pending.as_mut()).await {
    Ok(decided) => decided,
    Err(_elapsed) => {
      gate::post_interim(run, burst, place, language).await?;
      pending.await
    }
  }
}

/// Registers a decided burst's draft, then sends it by itself when the burst is under an hour old and its place allows
/// automatic sends. A draft that may not go out by itself starts no send.
async fn register_and_send(
  run: &Run<'_>,
  burst: &Burst,
  place: Place,
  decision: &Decision,
  reply: String,
) -> Result<String> {
  let reply_to = ReplyTo {
    channel: burst.channel.clone(),
    ts: record_ts(burst).to_string(),
    asker: asker_name(run, &burst.asker).await?,
    text: burst.text()?,
    place,
    kind: reply_kind(decision.kind)?,
    sources: decision.sources.iter().filter_map(|source| source.link.clone()).collect(),
    covered: covered_strings(burst),
  };
  let draft_id = run
    .features
    .hooks
    .draft_ops()?
    .register(
      run.features,
      NewDraft {
        session_id: run.session.to_string(),
        platform: "slack".to_string(),
        target: json!({
          "channel": burst.channel,
          "thread": burst.last.thread_ts.map(|thread| thread.to_string()),
        }),
        body: reply,
        replaces: None,
        reply_to: Some(reply_to),
        actor: ACTOR_SYSTEM,
      },
    )
    .await
    .map_err(|error| anyhow!("register the draft: {error:?}"))?;
  let line = format!("{} {}: drafted", burst.channel, record_ts(burst));
  if run.age_now(burst.last.ts)? > SEND_WITHIN_SECS || !gate::automatic_allowed(run, place)? {
    return Ok(line);
  }
  Ok(match send(run, &draft_id, &record_key(burst)).await? {
    SendOutcome::Sent(_) => format!("{} {}: sent", burst.channel, record_ts(burst)),
    SendOutcome::Held(held) => {
      let reason = held.reason;
      tracing::info!(event = "slack_auto_reply_held", channel = %burst.channel, %reason, "the draft stays for the operator");
      line
    }
  })
}

/// Sends one draft through the one send path, as a send the program starts. A post that this send makes is counted
/// toward the day's cap of its channel for the rest of the run. A hold that is final for the draft is marked on its
/// record, so no later run reads Slack for it.
async fn send(run: &Run<'_>, draft_id: &str, key: &Key) -> Result<SendOutcome> {
  let drafts = run.features.hooks.draft_ops()?;
  let check = AutoSend::new(run);
  let outcome = drafts
    .send(run.features, run.session, draft_id, Origin::Automatic(&check))
    .await
    .map_err(|error| anyhow!("send the draft {draft_id}: {error:?}"))?;
  if matches!(outcome, SendOutcome::Sent(_)) && check.returned_send() {
    posts::note_posted(run, &key.0);
  }
  if matches!(outcome, SendOutcome::Held(_)) && check.settled() {
    log::write_held(run.features, run.session, key).await?;
  }
  Ok(outcome)
}

/// Writes the skipped row of a burst that the decision leaves without a reply.
async fn skipped_row(
  run: &Run<'_>,
  burst: &Burst,
  place: Place,
  decision: &Decision,
) -> Result<String> {
  let reason = match decision.skip_reason {
    Some(SkipReason::External | SkipReason::ExternalUnknown) => RowReason::External,
    Some(SkipReason::Sensitive) => RowReason::Sensitive,
    Some(SkipReason::NoReply) => RowReason::NoReply,
    other => bail!("a burst without a reply has the skip reason {other:?}"),
  };
  let text = burst.text()?;
  let row = RowOf {
    channel: &burst.channel,
    ts: record_ts(burst),
    user: &burst.asker,
    text: &text,
    place,
    covered: &covered_times(burst),
  };
  write_row(run, row, reason).await?;
  Ok(format!("{} {}: skipped as {}", burst.channel, record_ts(burst), reason.as_str()))
}

/// The row of a burst whose decision failed for an hour: one row that says no reply could be written.
async fn no_reply_row(run: &Run<'_>, burst: &Burst) -> Result<String> {
  let place = place::of(&run.pipeline.slack().channel(&burst.channel).await?)?;
  let text = burst.text()?;
  let row = RowOf {
    channel: &burst.channel,
    ts: record_ts(burst),
    user: &burst.asker,
    text: &text,
    place,
    covered: &covered_times(burst),
  };
  write_row(run, row, RowReason::Undecided).await?;
  Ok(format!("{} {}: no reply could be written", burst.channel, record_ts(burst)))
}

/// Writes the row of a burst that the operator answered before any decision. No reply is wanted, and the row is marked
/// seen, since the operator's answer is the answer in Slack. The row covers the burst's messages, so no later run reads
/// them again.
async fn answered_row(run: &Run<'_>, burst: &Burst, place: Place) -> Result<String> {
  let text = burst.text()?;
  let row = RowOf {
    channel: &burst.channel,
    ts: record_ts(burst),
    user: &burst.asker,
    text: &text,
    place,
    covered: &covered_times(burst),
  };
  write_row(run, row, RowReason::NoReply).await?;
  log::write_seen(run.features, run.session, &record_key(burst)).await?;
  Ok(format!("{} {}: answered by the operator", burst.channel, record_ts(burst)))
}

/// The row of a burst that Slack would not let the run read for an hour. The burst is unknown, so the row takes the
/// trigger message's channel, record time, asker and text. A read error within the hour, or for a trigger outside the
/// window, ends the burst for this run, and the next run tries it again.
async fn unread_row(
  run: &Run<'_>,
  trigger: &Value,
  channel: &str,
  trigger_ts: SlackTs,
  error: anyhow::Error,
) -> Result<Option<String>> {
  let age = run.age_now(trigger_ts)?;
  if !(NO_REPLY_ROW_AFTER_SECS..=IGNORE_AFTER_SECS).contains(&age) {
    return Err(error);
  }
  let Some(_claim) = guard::claim(run.session, channel, trigger_ts) else {
    return Ok(None);
  };
  let ts = message::search_reference(channel, trigger)?.thread_ts.unwrap_or(trigger_ts);
  tracing::warn!(
    event = "slack_auto_reply_no_reply_row",
    channel = %channel,
    error = %format!("{error:#}"),
    "the burst could not be read for an hour; the operator gets a row"
  );
  let user = message::user(trigger).context("Slack message names no user")?;
  let place = place::of(&run.pipeline.slack().channel(channel).await?)?;
  let row =
    RowOf { channel, ts, user, text: message::text(trigger)?, place, covered: &[trigger_ts] };
  write_row(run, row, RowReason::Undecided).await?;
  Ok(Some(format!("{channel} {ts}: no reply could be written")))
}

/// The fields of a row that the run writes for a burst or a trigger. `user` is the asker's Slack id.
struct RowOf<'a> {
  channel: &'a str,
  ts: SlackTs,
  user: &'a str,
  text: &'a str,
  place: Place,
  covered: &'a [SlackTs],
}

async fn write_row(run: &Run<'_>, row: RowOf<'_>, reason: RowReason) -> Result<()> {
  let asker = asker_name(run, row.user).await?;
  log::write_skipped(
    run.features,
    run.session,
    SkippedRow {
      channel: row.channel,
      ts: row.ts,
      asker: &asker,
      text: row.text,
      place: row.place,
      reason,
      covered: row.covered,
    },
  )
  .await
}

/// The Slack times of the messages a burst covers: the asker's messages in it, in time order.
fn covered_times(burst: &Burst) -> Vec<SlackTs> {
  burst.messages.iter().map(|(ts, _)| *ts).collect()
}

/// The same times as the record's `covered` field holds them.
fn covered_strings(burst: &Burst) -> Vec<String> {
  covered_times(burst).iter().map(ToString::to_string).collect()
}

/// The display name of a Slack user, which the rows and the drafts show.
async fn asker_name(run: &Run<'_>, user: &str) -> Result<String> {
  let profile = run.pipeline.slack().user(user).await?;
  for field in ["/profile/display_name", "/profile/real_name", "/real_name"] {
    if let Some(name) =
      profile.pointer(field).and_then(Value::as_str).filter(|name| !name.is_empty())
    {
      return Ok(name.to_string());
    }
  }
  bail!("Slack user {user} has no display name")
}

fn reply_kind(kind: Kind) -> Result<ReplyKind> {
  match kind {
    Kind::Answer => Ok(ReplyKind::Answer),
    Kind::NeedsOperator => Ok(ReplyKind::NeedsOperator),
    other => bail!("a decision with a reply has the kind {other:?}"),
  }
}
