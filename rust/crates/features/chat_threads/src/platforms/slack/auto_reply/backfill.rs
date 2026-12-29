//! `charliebot slack auto-reply backfill`: for each burst sent to the operator in a date range, the pipeline's decision
//! as one JSON line. Only Slack reads leave the process; the output file is the one write. A burst that fails writes an
//! error line in its place, and the run goes on to the next burst.

use std::collections::{BTreeMap, HashSet};
use std::fmt::{self, Display, Formatter};
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

use anyhow::{Context, Result, bail};
use charliebot_agents::cli_host::CliHost;
use chrono::NaiveDate;
use chrono_tz::Tz;
use serde::Serialize;
use serde_json::Value;

use super::burst::{TRACE_WINDOW_SECS, WAIT_SECS};
use super::burst_read;
use super::decision::Decision;
use super::message;
use super::operator_answer;
use super::pipeline::{Pipeline, Timing};
use super::reader::SearchSort;
use super::ts::SlackTs;

/// The file mode of the output: the replies and the messages in it are the operator's.
const OUTPUT_MODE: u32 = 0o600;
/// The start of every record line. A record's first key is its place's channel id.
const RECORD_START: &[u8] = br#"{"place":{"channel_id":""#;

/// The date range of a backfill, as days and as the Slack times of its first midnight and the midnight after its last
/// day.
pub struct Range {
  pub first_day: NaiveDate,
  pub last_day: NaiveDate,
  pub start: SlackTs,
  pub end: SlackTs,
}

impl Range {
  pub fn parse(from: &str, to: &str, tz: Tz) -> Result<Range> {
    let first_day = NaiveDate::parse_from_str(from, "%Y-%m-%d")
      .with_context(|| format!("--from {from} is not a YYYY-MM-DD date"))?;
    let last_day = NaiveDate::parse_from_str(to, "%Y-%m-%d")
      .with_context(|| format!("--to {to} is not a YYYY-MM-DD date"))?;
    if last_day < first_day {
      bail!("--to {to} is before --from {from}");
    }
    let after_last = last_day.succ_opt().context("the range ends past the calendar")?;
    Ok(Range {
      first_day,
      last_day,
      start: SlackTs::start_of_day(first_day, tz)?,
      end: SlackTs::start_of_day(after_last, tz)?,
    })
  }

  /// The range of the messages from `start` up to `end`, with the UTC days of the two times as its days. The search pads
  /// those days by a day on each side, and the exact times apply to each message.
  pub fn between(start: SlackTs, end: SlackTs) -> Result<Range> {
    Ok(Range { first_day: start.utc_date()?, last_day: end.utc_date()?, start, end })
  }

  /// The date bounds of the search, padded by a day on each side because search dates are coarse. The exact range is
  /// applied to each message's time.
  pub(super) fn search_dates(&self) -> Result<String> {
    let before_first = self.first_day.pred_opt().context("the range starts before the calendar")?;
    let after_last = self
      .last_day
      .succ_opt()
      .and_then(|day| day.succ_opt())
      .context("the range ends past the calendar")?;
    Ok(format!("after:{before_first} before:{after_last}"))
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

/// What one trigger came to.
enum Outcome {
  Written(Box<Record>),
  /// The trigger is a bot's post. The pipeline ignores bots, so it is no burst.
  BotPost,
  /// The trigger's burst has a decided line, from this run or an earlier one, or is decided by an earlier trigger.
  AlreadyDecided,
}

/// Runs the backfill of `range` with the process host's pipeline and writes `output`.
pub async fn run(host: &CliHost, from: &str, to: &str, output: &Path) -> Result<BackfillSummary> {
  let tz: Tz = host
    .cfg
    .timezone
    .parse()
    .map_err(|error| anyhow::anyhow!("timezone {} is not known: {error}", host.cfg.timezone))?;
  let range = Range::parse(from, to, tz)?;
  let pipeline = Pipeline::open(host).await?;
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
    match decide_trigger(pipeline, &trigger, &mut handled).await {
      Ok(Outcome::Written(record)) => {
        append(&mut file, &record)?;
        summary.written += 1;
      }
      Ok(Outcome::BotPost) => summary.bot_posts += 1,
      Ok(Outcome::AlreadyDecided) => summary.already_decided += 1,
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

/// The line of the burst that holds `trigger`, or why it has none. The read decides whether the trigger is a bot's post:
/// a search match carries no bot fields, so the message is read before it is judged. A burst's key joins `handled`
/// before its decision, so a burst that fails is not tried again by its other triggers in the same run.
async fn decide_trigger(
  pipeline: &Pipeline<'_>,
  trigger: &Value,
  handled: &mut HashSet<(String, String)>,
) -> Result<Outcome> {
  let channel = channel_id(trigger)?;
  let reference = message::search_reference(&channel, trigger)?;
  let direct = trigger.get("channel").is_some_and(message::is_direct);
  let trace_as_of = reference.ts.plus_secs(TRACE_WINDOW_SECS);
  let Some(found) =
    burst_read::read_settled(pipeline.slack(), &reference, trace_as_of, direct).await?
  else {
    return Ok(Outcome::BotPost);
  };
  let last = found.last;
  if !handled.insert((channel.clone(), last.ts.to_string())) {
    return Ok(Outcome::AlreadyDecided);
  }
  let as_of = last.ts.plus_secs(WAIT_SECS);
  let Some(decided) = pipeline.decide(&last, as_of, Timing::Backfill, direct).await? else {
    bail!("the burst's last message {} is a bot's post", last.ts);
  };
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
  let link = pipeline.slack().permalink(&channel, last.ts).await?;
  Ok(Outcome::Written(Box::new(Record {
    place: Place {
      channel_id: channel.clone(),
      channel_name: channel_name(pipeline, &channel).await?,
      thread_ts: last.thread_ts,
    },
    asker: burst.asker.clone(),
    ts: last.ts,
    as_of,
    message: MessageOut { text: burst.text()?, link },
    decision: decided.decision,
    operator_first_answer: answer.map(|(ts, text)| AnswerOut {
      text,
      ts,
      delay_seconds: ts.secs_since(last.ts),
    }),
  })))
}

/// The messages sent to the operator in the range: `to:me` matches and messages that mention the operator, from someone
/// other than the operator, in time order and each once. A bot's post can be among them: the search match does not say
/// it is a bot's, so `decide_trigger` decides that from the read.
pub(crate) async fn trigger_messages(pipeline: &Pipeline<'_>, range: &Range) -> Result<Vec<Value>> {
  let dates = range.search_dates()?;
  let queries = [format!("to:me {dates}"), format!("<@{}> {dates}", pipeline.operator_id())];
  let mut found: BTreeMap<(SlackTs, String), Value> = BTreeMap::new();
  for query in &queries {
    let mut page = 1;
    loop {
      let (matches, pages) = pipeline.slack().search(query, SearchSort::Timestamp, page).await?;
      for hit in matches {
        let ts = message::ts(&hit)?;
        if ts < range.start || ts >= range.end {
          continue;
        }
        if message::user(&hit) == Some(pipeline.operator_id()) {
          continue;
        }
        found.entry((ts, channel_id(&hit)?)).or_insert(hit);
      }
      if page >= pages {
        break;
      }
      page += 1;
    }
  }
  Ok(found.into_values().collect())
}

fn channel_id(message: &Value) -> Result<String> {
  message
    .pointer("/channel/id")
    .and_then(Value::as_str)
    .map(str::to_string)
    .context("Slack message names no channel id")
}

async fn channel_name(pipeline: &Pipeline<'_>, channel: &str) -> Result<Option<String>> {
  let object = pipeline.slack().channel(channel).await?;
  Ok(object.get("name").and_then(Value::as_str).map(str::to_string))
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
fn append(file: &mut File, record: &impl Serialize) -> Result<()> {
  let mut line = serde_json::to_vec(record)?;
  line.push(b'\n');
  file.write_all(&line)?;
  file.sync_data()?;
  Ok(())
}

/// The error line of a burst that failed, placed by the message that the run found it from. The line names the thread
/// only when the match's permalink does; a match without one still gets its line, with the error that says why.
fn error_line(trigger: &Value, error: String) -> Result<ErrorLine> {
  let channel = channel_id(trigger)?;
  Ok(ErrorLine {
    place: Place {
      channel_id: channel,
      channel_name: None,
      thread_ts: message::permalink_thread(trigger)?,
    },
    asker: message::user(trigger)
      .context("a message sent to the operator names no user")?
      .to_string(),
    ts: message::ts(trigger)?,
    error,
  })
}

/// One burst's decided line.
#[derive(Serialize)]
struct Record {
  place: Place,
  asker: String,
  /// The burst's last message.
  ts: SlackTs,
  as_of: SlackTs,
  message: MessageOut,
  decision: Decision,
  operator_first_answer: Option<AnswerOut>,
}

/// A burst that failed. It is not a decided line, so a later run tries it again.
#[derive(Serialize)]
struct ErrorLine {
  place: Place,
  asker: String,
  ts: SlackTs,
  error: String,
}

#[derive(Serialize)]
struct Place {
  channel_id: String,
  channel_name: Option<String>,
  /// The thread of the record's message: None when that message is at the top level. A burst at the top level can end
  /// with a reply in a thread of its own messages, and then the record names that thread.
  thread_ts: Option<SlackTs>,
}

#[derive(Serialize)]
struct MessageOut {
  text: String,
  link: String,
}

#[derive(Serialize)]
struct AnswerOut {
  text: String,
  ts: SlackTs,
  delay_seconds: i64,
}
