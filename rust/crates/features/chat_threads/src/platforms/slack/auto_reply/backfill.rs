//! `charliebot slack auto-reply backfill`: for each burst sent to the operator in a date range, the pipeline's decision
//! as one JSON line. Only Slack reads leave the process; the output file is the one write. A burst that fails writes an
//! error line in its place, and the run goes on to the next burst.

use std::collections::{BTreeMap, HashSet};
use std::fmt::{self, Display, Formatter};
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use charliebot_agents::cli_host::CliHost;
use chrono::{Days, NaiveDate};
use chrono_tz::Tz;
use serde::Serialize;
use serde_json::{Value, json};

use super::burst::{TRACE_WINDOW_SECS, WAIT_SECS};
use super::burst_read;
use super::message;
use super::operator_answer;
use super::pipeline::{Pipeline, Timing};
use super::ts::{self, SlackTs};

/// The file mode of the output: the replies and the messages in it are the operator's.
const OUTPUT_MODE: u32 = 0o600;
/// The start of every record line. A record's first key is its place's channel id.
const RECORD_START: &[u8] = br#"{"place":{"channel_id":""#;

/// The messages that a search looks for: from `start` up to `end`, which is left out.
pub struct Range {
  start: SlackTs,
  end: SlackTs,
  /// The date bounds of the search, padded by a day on each side because search dates are coarse. The exact range is
  /// applied to each message's time.
  pub(super) search_dates: String,
}

impl Range {
  /// The days `from` to `to` in `tz`, both included.
  pub fn parse(from: &str, to: &str, tz: Tz) -> Result<Range> {
    let day = |flag: &str, text: &str| {
      NaiveDate::parse_from_str(text, "%Y-%m-%d")
        .with_context(|| format!("{flag} {text} is not a YYYY-MM-DD date"))
    };
    let (first_day, last_day) = (day("--from", from)?, day("--to", to)?);
    if last_day < first_day {
      bail!("--to {to} is before --from {from}");
    }
    let after_last = last_day.succ_opt().context("the range ends past the calendar")?;
    let (start, end) =
      (SlackTs::start_of_day(first_day, tz)?, SlackTs::start_of_day(after_last, tz)?);
    Range::searched_on(first_day, last_day, start, end)
  }

  /// The range from `start` up to `end`, searched on the UTC days of the two times.
  pub fn between(start: SlackTs, end: SlackTs) -> Result<Range> {
    Range::searched_on(start.utc_date()?, end.utc_date()?, start, end)
  }

  fn searched_on(first: NaiveDate, last: NaiveDate, start: SlackTs, end: SlackTs) -> Result<Range> {
    let before_first = first.pred_opt().context("the range starts before the calendar")?;
    let after_last =
      last.checked_add_days(Days::new(2)).context("the range ends past the calendar")?;
    Ok(Range { start, end, search_dates: format!("after:{before_first} before:{after_last}") })
  }
}

/// What one backfill run did with each trigger it found: it wrote a decided line, wrote an error line, or left the
/// trigger without a line because the trigger is a bot's post or its burst is already decided.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct BackfillSummary {
  pub written: usize,
  pub errors: usize,
  pub bot_posts: usize,
  pub already_decided: usize,
}

impl Display for BackfillSummary {
  fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
    let triggers = self.written + self.errors + self.bot_posts + self.already_decided;
    write!(
      f,
      "backfill read {triggers} triggers: wrote {} burst lines, {} errors, {} bot posts, {} already decided",
      self.written, self.errors, self.bot_posts, self.already_decided
    )
  }
}

/// Runs the backfill of `range` with the process host's pipeline and writes `output`.
pub async fn run(host: &CliHost, from: &str, to: &str, output: &Path) -> Result<BackfillSummary> {
  let range = Range::parse(from, to, ts::timezone(&host.cfg)?)?;
  let (registry, pool) = (Arc::clone(&host.registry), Arc::clone(&host.pool));
  let pipeline = Pipeline::open_with(&host.cfg, registry, &host.base_env.values, pool).await?;
  write_lines(&pipeline, &range, output).await
}

/// Writes one line for each burst of `range` that `output` does not already decide, and appends each as it is decided.
/// A decided line is keyed by its channel and its burst's last message, so a run after a stop adds only the missing
/// bursts. A burst that fails writes an error line, which a later run does not count as decided, so it tries that burst
/// again.
pub async fn write_lines(
  pipeline: &Pipeline<'_>,
  range: &Range,
  output: &Path,
) -> Result<BackfillSummary> {
  let mut handled = read_written(output)?;
  let mut file = open_output(output)?;
  let mut summary = BackfillSummary::default();
  for trigger in trigger_messages(pipeline, range).await? {
    match decide_trigger(pipeline, &trigger, &mut handled, &mut summary).await {
      Ok(Some(record)) => {
        append(&mut file, &record)?;
        summary.written += 1;
      }
      Ok(None) => {}
      Err(error) => {
        let text = format!("{error:#}");
        tracing::warn!(event = "slack_auto_reply_backfill_burst_failed", error = %text, "a burst failed; the run goes on");
        append(&mut file, &error_line(&trigger, text)?)?;
        summary.errors += 1;
      }
    }
  }
  Ok(summary)
}

/// The decided line of the burst that holds `trigger`. None, counted in `summary`, when the trigger is a bot's post,
/// which the pipeline ignores, or when an earlier trigger or an earlier run has its burst. The read decides whether the
/// trigger is a bot's post: a search match carries no bot fields, so the message is read before it is judged. A burst's
/// key joins `handled` before its decision, so a burst that fails is not tried again by its other triggers in the same
/// run.
///
/// The line's `ts` is the burst's last message, and `place.thread_ts` is that message's thread, or null at the top
/// level. A burst at the top level can end with a reply in a thread of its own messages, and then the line names that
/// thread.
async fn decide_trigger(
  pipeline: &Pipeline<'_>,
  trigger: &Value,
  handled: &mut HashSet<(String, String)>,
  summary: &mut BackfillSummary,
) -> Result<Option<Value>> {
  let channel = channel_of(trigger)?;
  let reference = message::search_reference(channel, trigger)?;
  let direct = trigger.get("channel").is_some_and(message::is_direct);
  let trace_as_of = reference.ts.plus_secs(TRACE_WINDOW_SECS);
  let Some(found) = burst_read::read_settled(
    pipeline.slack(),
    &reference,
    trace_as_of,
    direct,
    pipeline.operator_id(),
  )
  .await?
  else {
    summary.bot_posts += 1;
    return Ok(None);
  };
  let last = found.last;
  if !handled.insert((channel.to_string(), last.ts.to_string())) {
    summary.already_decided += 1;
    return Ok(None);
  }
  let as_of = last.ts.plus_secs(WAIT_SECS);
  let started = Instant::now();
  let Some(decided) = pipeline.decide(&last, as_of, Timing::Backfill, direct).await? else {
    bail!("the burst's last message {} is a bot's post", last.ts);
  };
  let elapsed = started.elapsed();
  if decided.burst.last.ts != last.ts {
    bail!("the burst moved between its reads: it now ends at {}", decided.burst.last.ts);
  }
  let burst = &decided.burst;
  // The record measures how soon the operator answers in person, so agent sessions' replies are left out.
  let answer = operator_answer::first_answer(
    pipeline.slack(),
    pipeline.operator_id(),
    burst,
    burst,
    direct,
    false,
  )
  .await?;
  let link = pipeline.slack().permalink(channel, last.ts).await?;
  let mut decision = serde_json::to_value(decided.decision)?;
  decision["elapsed_ms"] = json!(elapsed.as_millis());
  Ok(Some(json!({
    "place": {
      "channel_id": channel,
      "channel_name": pipeline.slack().channel(channel).await?.get("name").and_then(Value::as_str),
      "thread_ts": last.thread_ts,
    },
    "asker": burst.asker,
    "ts": last.ts,
    "as_of": as_of,
    "message": {"text": burst.text()?, "link": link},
    "decision": decision,
    "operator_first_answer": answer.map(|answer| AnswerOut {
      delay_seconds: answer.ts.secs_since(last.ts),
      text: answer.text,
      ts: answer.ts,
    }),
  })))
}

#[derive(Serialize)]
struct AnswerOut {
  text: String,
  ts: SlackTs,
  delay_seconds: i64,
}

/// The messages sent to the operator in the range: `to:me` matches and messages that mention the operator, from someone
/// other than the operator, in time order and each once. A bot's post can be among them, because the search match does
/// not say it is a bot's: the cron handler asks the author's user object, and the backfill decides from its read.
pub(crate) async fn trigger_messages(pipeline: &Pipeline<'_>, range: &Range) -> Result<Vec<Value>> {
  let (dates, operator) = (&range.search_dates, pipeline.operator_id());
  let mut found: BTreeMap<(SlackTs, String), Value> = BTreeMap::new();
  for query in [format!("to:me {dates}"), format!("<@{operator}> {dates}")] {
    for hit in pipeline.slack().search_all(&query).await? {
      let ts = message::ts(&hit)?;
      if (range.start..range.end).contains(&ts) && message::user(&hit) != Some(operator) {
        found.entry((ts, channel_of(&hit)?.to_string())).or_insert(hit);
      }
    }
  }
  Ok(found.into_values().collect())
}

fn channel_of(hit: &Value) -> Result<&str> {
  message::channel_id(hit).context("Slack message names no channel id")
}

/// The keys of the decided lines `output` already holds: the channel and the last message of each burst. An error line
/// is not a decided line. Every complete line is validated before the file changes, so a file that is not this output
/// fails with its bytes kept. A last line without its newline is a record that a stop cut short: it is removed, so the
/// burst it held is decided again. Any other last line fails the run.
fn read_written(output: &Path) -> Result<HashSet<(String, String)>> {
  let existing = match fs::read(output) {
    Ok(bytes) => bytes,
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(HashSet::new()),
    Err(error) => return Err(error).with_context(|| format!("read {}", output.display())),
  };
  let complete = existing.iter().rposition(|byte| *byte == b'\n').map_or(0, |index| index + 1);
  let mut written = HashSet::new();
  for (number, line) in existing[..complete].split(|byte| *byte == b'\n').enumerate() {
    if line.is_empty() {
      continue;
    }
    let record: Value = serde_json::from_slice(line)
      .with_context(|| format!("{} line {} is not a JSON record", output.display(), number + 1))?;
    let channel = record.pointer("/place/channel_id").and_then(Value::as_str);
    let ts = record.get("ts").and_then(Value::as_str);
    let (Some(channel), Some(ts)) = (channel, ts) else {
      bail!("{} line {} has no burst key", output.display(), number + 1);
    };
    if record.get("error").is_none() {
      written.insert((channel.to_string(), ts.to_string()));
    }
  }
  let torn = &existing[complete..];
  if !torn.is_empty() {
    if !(RECORD_START.starts_with(torn) || torn.starts_with(RECORD_START)) {
      bail!("{} ends with text that is not a record; the file is left unchanged", output.display());
    }
    OpenOptions::new()
      .write(true)
      .open(output)
      .and_then(|file| file.set_len(complete as u64))
      .with_context(|| format!("cut the torn line from {}", output.display()))?;
  }
  Ok(written)
}

/// The output file, opened for appending at mode 0600.
fn open_output(output: &Path) -> Result<File> {
  let file = OpenOptions::new()
    .create(true)
    .append(true)
    .mode(OUTPUT_MODE)
    .open(output)
    .with_context(|| format!("open {}", output.display()))?;
  file
    .set_permissions(Permissions::from_mode(OUTPUT_MODE))
    .with_context(|| format!("set the mode of {}", output.display()))?;
  Ok(file)
}

/// Appends one record as one line and syncs it, so a stop leaves whole lines only.
fn append(file: &mut File, record: &Value) -> Result<()> {
  let mut line = serde_json::to_vec(record)?;
  line.push(b'\n');
  file.write_all(&line)?;
  file.sync_data()?;
  Ok(())
}

/// The error line of a burst that failed, placed by the message that the run found it from. The line names the thread
/// only when the match's permalink does; a match without one still gets its line, with the error that says why. It is
/// not a decided line, so a later run tries the burst again.
fn error_line(trigger: &Value, error: String) -> Result<Value> {
  Ok(json!({
    "place": {
      "channel_id": channel_of(trigger)?,
      "channel_name": null,
      "thread_ts": message::permalink_thread(trigger)?,
    },
    "asker": message::user(trigger).context("a message sent to the operator names no user")?,
    "ts": message::ts(trigger)?,
    "error": error,
  }))
}
