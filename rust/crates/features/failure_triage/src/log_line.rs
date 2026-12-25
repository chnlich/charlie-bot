//! One line of a server log: its stamp, level, event and fields.

use std::sync::LazyLock;

use charliebot_core::instance_zone;
use charliebot_core::logline;
use charliebot_core::logline::Row;
use charliebot_core::timefmt;
use jiff::Timestamp;
use jiff::civil::DateTime;
use regex::Regex;
use serde_json::Value;

/// The stamp at the start of a text log line and the bytes it spans.
static TEXT_STAMP: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"^(\d{4}-\d{2}-\d{2})[ T](\d{2}:\d{2}:\d{2})(?:\.(\d+))?(Z?)")
    .expect("the log stamp expression is valid")
});

pub(crate) struct LogRecord {
  pub(crate) instant: Timestamp,
  pub(crate) level: String,
  pub(crate) event: String,
  pub(crate) message: String,
  pub(crate) line: String,
}

pub(crate) fn parse_log_line(line: &str) -> Option<LogRecord> {
  let trimmed = line.trim();
  if trimmed.starts_with('{') {
    let value: Value = serde_json::from_str(trimmed).ok()?;
    let instant = value.get("timestamp")?.as_str()?.parse::<Timestamp>().ok()?;
    let row = logline::parse(trimmed)?;
    let message = log_message(&row);
    return Some(LogRecord {
      instant,
      level: logline::level(trimmed)?,
      event: row.event,
      message,
      line: trimmed.to_string(),
    });
  }
  let (instant, rest) = parse_text_stamp(trimmed)?;
  let canonical = format!("{}{rest}", timefmt::log_timestamp_of(instant));
  let row = logline::parse(&canonical)?;
  let message = log_message(&row);
  Some(LogRecord {
    instant,
    level: logline::level(&canonical)?,
    event: row.event,
    message,
    line: trimmed.to_string(),
  })
}

fn log_message(row: &Row) -> String {
  row.fields.iter().map(|(key, value)| format!("{key}={value}")).collect::<Vec<_>>().join(" ")
}

/// The instant of a text log stamp and the text after it. A stamp without `Z` is local time in the instance zone, as the launcher
/// wrote it before the server wrote UTC stamps.
fn parse_text_stamp(line: &str) -> Option<(Timestamp, &str)> {
  let caps = TEXT_STAMP.captures(line)?;
  let whole = caps.get(0)?;
  let date = caps.get(1)?.as_str();
  let time = caps.get(2)?.as_str();
  let fraction = caps.get(3).map(|part| part.as_str()).unwrap_or("0");
  let instant = if caps.get(4).is_some_and(|zone| zone.as_str() == "Z") {
    format!("{date}T{time}.{fraction}Z").parse::<Timestamp>().ok()?
  } else {
    let zone = instance_zone::zone().ok()?;
    let local = format!("{date}T{time}.{fraction}").parse::<DateTime>().ok()?;
    zone.to_zoned(local).ok()?.timestamp()
  };
  Some((instant, &line[whole.end()..]))
}
