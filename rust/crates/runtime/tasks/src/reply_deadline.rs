//! The post-reply hint for a future date the session has not covered. A reply verb prints it after its post when
//! the reply text names a future date and the session holds no pending trigger and no enabled scheduled task bound
//! to it: the reply named a day the session must still act on and nothing will wake it then. The hint only
//! informs — the reply is already posted, the verb still exits 0 and prints the line to stderr, so stdout's JSON
//! still parses. Nothing here can hold, delay or refuse a reply: an unresolved zone gives no hint, an
//! unreadable trigger directory or cron file counts as no cover, and no model call runs.
//!
//! The date scan reads the reply as prose. Dates inside code, links, bare URLs and quoted (`>`) lines do
//! not count. A mention counts only from two days after `today` on — a reply that says "today" in a zone
//! ahead of the instance's reads as tomorrow here — and a date without a year counts as its next occurrence
//! only when that is within 90 days; a farther one reads as a past date, such as the day of an old recording.
//! `today` is the instance zone's day — the zone a verb's host install set — or the host's own when the verb
//! composed no host.

use std::ops::Range;
use std::path::Path;
use std::sync::LazyLock;

use charliebot_core::config;
use charliebot_core::instance_zone;
use charliebot_store::enabled_bound_sessions;
use charliebot_store::layout;
use charliebot_store::trigger_files;
use charliebot_user_text_checks::code_and_link_ranges;
use jiff::civil::Date;
use jiff::{Span, Timestamp, Zoned};
use regex::{Captures, Regex};

/// `2027-01-09` and `2027-1-9`: a four-digit year and one- or two-digit month and day, hyphen-joined.
static ISO_DATE: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"(?:^|[^0-9])(?P<date>(?P<year>[0-9]{4})-(?P<month>[0-9]{1,2})-(?P<day>[0-9]{1,2}))")
    .expect("the ISO date pattern is valid")
});

/// `2027 年 1 月 9 日`, `1 月 9 日`, `1月9日`: an optional four-digit year before `年`, and a one- or two-digit
/// month and day around `月` and `日`.
static CN_DATE: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(concat!(
    r"(?:^|[^0-9])(?P<date>(?:(?P<year>[0-9]{4})\s*\u{5E74}\s*)?",
    r"(?P<month>[0-9]{1,2})\s*\u{6708}\s*(?P<day>[0-9]{1,2})\s*\u{65E5})",
  ))
  .expect("the Chinese date pattern is valid")
});

/// `Jan 9`, `January 9, 2027`: an English month name, a one- or two-digit day and an optional four-digit year.
static EN_DATE: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(concat!(
    r"(?:^|[^\p{L}])(?P<date>(?P<month>(?i:Jan(?:uary)?|Feb(?:ruary)?|Mar(?:ch)?|Apr(?:il)?|May|",
    r"Jun(?:e)?|Jul(?:y)?|Aug(?:ust)?|Sep(?:t|tember)?|Oct(?:ober)?|Nov(?:ember)?|Dec(?:ember)?))",
    r"\.?\s+(?P<day>[0-9]{1,2})(?:\s*,?\s*(?P<year>[0-9]{4}))?)",
  ))
  .expect("the English date pattern is valid")
});

/// A bare `http(s)://` or `www.` URL: its digits can look like a date but name no day.
static BARE_URL: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"(?i)(?:https?://|\bwww\.)\S+").expect("the bare URL pattern is valid")
});

/// One date mention a reply makes: where its text starts and the year (when written), month and day it names.
struct Mention {
  /// Byte offset where the date text starts; the prose-exclusion check reads it.
  start: usize,
  year: Option<i16>,
  month: i8,
  day: i8,
}

/// The fewest days after `today` that a mentioned date may lie and still count: a reply often says "today"
/// in a zone ahead of the instance's, which reads as tomorrow here.
const MINIMUM_LEAD_DAYS: i64 = 2;

/// The most days after `today` that a yearless date's next occurrence may lie and still count: a mention
/// whose next occurrence is farther reads as a past date — the day of an old recording — not a deadline.
const YEARLESS_HORIZON_DAYS: i64 = 90;

/// The hint line for a reply `text` posted by `session_id`, or `None` when the text names no future date in
/// prose or the session already holds a pending trigger or an enabled scheduled task bound to it. A counted
/// date always lies past what `charliebot session trigger` accepts without watch targets, so the hint names
/// a scheduled task alone. The check reads only the home's files and the clock; it gives no hint rather than
/// fail when the zone does not resolve.
pub fn hint(home: &Path, session_id: &str, text: &str) -> Option<String> {
  let now = Timestamp::now().to_zoned(instance_zone::zone().ok()?);
  hint_on(home, session_id, text, now)
}

fn hint_on(home: &Path, session_id: &str, text: &str, now: Zoned) -> Option<String> {
  let date = future_date(text, now.date())?;
  if covered(home, session_id) {
    return None;
  }
  Some(format!(
    "note: the reply names {date} and this session has no pending trigger or enabled scheduled task; \
     a scheduled task in `config.d/cron.d/` registers the reminder"
  ))
}

/// The first date `text` names in prose order that counts, or `None`. A mention inside an excluded range or
/// one that does not resolve to a counting date does not count; the scan moves to the next.
fn future_date(text: &str, today: Date) -> Option<Date> {
  let excluded = excluded_ranges(text);
  prose_mentions(text)
    .into_iter()
    .filter(|mention| !excluded.iter().any(|range| range.contains(&mention.start)))
    .find_map(|mention| resolve(&mention, today))
}

/// Every date mention `text` makes, in text order, before the prose exclusions apply.
fn prose_mentions(text: &str) -> Vec<Mention> {
  let mut mentions = Vec::new();
  for captures in ISO_DATE.captures_iter(text) {
    if let Some(mention) = iso_mention(&captures, text) {
      mentions.push(mention);
    }
  }
  for captures in CN_DATE.captures_iter(text) {
    if let Some(mention) = cn_mention(&captures) {
      mentions.push(mention);
    }
  }
  for captures in EN_DATE.captures_iter(text) {
    if let Some(mention) = en_mention(&captures, text) {
      mentions.push(mention);
    }
  }
  mentions.sort_by_key(|mention| mention.start);
  mentions
}

/// The mention an ISO match makes, or `None` when a digit runs the match on (`2027-01-099` is no day).
fn iso_mention(captures: &Captures, text: &str) -> Option<Mention> {
  let whole = captures.get(0).expect("a match has group 0");
  if digit_follows(text, whole.end()) {
    return None;
  }
  Some(Mention {
    start: date_start(captures),
    year: Some(number(captures, "year")? as i16),
    month: number(captures, "month")? as i8,
    day: number(captures, "day")? as i8,
  })
}

/// The mention a Chinese-form match makes.
fn cn_mention(captures: &Captures) -> Option<Mention> {
  Some(Mention {
    start: date_start(captures),
    year: number(captures, "year").map(|year| year as i16),
    month: number(captures, "month")? as i8,
    day: number(captures, "day")? as i8,
  })
}

/// The mention an English-form match makes, or `None` when a digit runs the match on (`Jan 9 20275` names no
/// such year).
fn en_mention(captures: &Captures, text: &str) -> Option<Mention> {
  let whole = captures.get(0).expect("a match has group 0");
  if digit_follows(text, whole.end()) {
    return None;
  }
  let name = captures.name("month").expect("the pattern captures month").as_str();
  Some(Mention {
    start: date_start(captures),
    year: number(captures, "year").map(|year| year as i16),
    month: english_month(name)?,
    day: number(captures, "day")? as i8,
  })
}

/// Byte offset where a match's `date` group starts: the first digit or letter of the date, past the boundary
/// character the pattern consumed.
fn date_start(captures: &Captures) -> usize {
  captures.name("date").expect("the pattern captures date").start()
}

fn number(captures: &Captures, name: &str) -> Option<i64> {
  captures.name(name).and_then(|found| found.as_str().parse().ok())
}

/// The month number an English month name gives; the match already limited it to a real name.
fn english_month(name: &str) -> Option<i8> {
  let lowered = name.get(..3)?.to_ascii_lowercase();
  Some(match lowered.as_str() {
    "jan" => 1,
    "feb" => 2,
    "mar" => 3,
    "apr" => 4,
    "may" => 5,
    "jun" => 6,
    "jul" => 7,
    "aug" => 8,
    "sep" => 9,
    "oct" => 10,
    "nov" => 11,
    "dec" => 12,
    _ => return None,
  })
}

/// Whether an ASCII digit sits just past `end`: a longer digit run means the match is part of something else.
fn digit_follows(text: &str, end: usize) -> bool {
  text.as_bytes().get(end).is_some_and(|byte| byte.is_ascii_digit())
}

/// The byte ranges of `text` where a date mention does not count: code, links, bare URLs and quoted
/// lines.
fn excluded_ranges(text: &str) -> Vec<Range<usize>> {
  let mut ranges = code_and_link_ranges(text).unwrap_or_else(|error| {
    tracing::debug!(error = %error, "reply_deadline_markup_scan_failed");
    Vec::new()
  });
  ranges.extend(BARE_URL.find_iter(text).map(|found| found.range()));
  let mut offset = 0;
  for line in text.split_inclusive('\n') {
    if line.trim_start().starts_with('>') {
      ranges.push(offset..offset + line.len());
    }
    offset += line.len();
  }
  ranges.sort_by_key(|range| range.start);
  ranges
}

/// The date a mention counts as, or `None` for a past, impossible or too-near one. A mention with a year is
/// that date; one without is its next occurrence, which counts only within [`YEARLESS_HORIZON_DAYS`] of
/// `today`. Either form counts only from [`MINIMUM_LEAD_DAYS`] after `today` on.
fn resolve(mention: &Mention, today: Date) -> Option<Date> {
  let earliest = today.checked_add(Span::new().days(MINIMUM_LEAD_DAYS)).ok()?;
  match mention.year {
    Some(year) => {
      let date = Date::new(year, mention.month, mention.day).ok()?;
      (date >= earliest).then_some(date)
    }
    None => {
      let horizon = today.checked_add(Span::new().days(YEARLESS_HORIZON_DAYS)).ok()?;
      next_occurrence(mention.month, mention.day, today)
        .filter(|date| *date >= earliest && *date <= horizon)
    }
  }
}

/// The next date after `today` that falls on `month`-`day`, or `None` when no year in reach holds it — a
/// February 29 between leap years.
fn next_occurrence(month: i8, day: i8, today: Date) -> Option<Date> {
  (today.year()..=today.year() + 1)
    .filter_map(|year| Date::new(year, month, day).ok())
    .find(|date| *date > today)
}

/// Whether the session already holds a wait for the date: a pending trigger of its own, or an enabled scheduled
/// task bound to it. A file the check cannot read leaves the session uncovered, so the hint still prints.
fn covered(home: &Path, session_id: &str) -> bool {
  pending_trigger(home, session_id) || enabled_binding(home, session_id)
}

fn pending_trigger(home: &Path, session_id: &str) -> bool {
  let session_dir = config::sessions_dir_in(home).join(session_id);
  trigger_files::pending_trigger_state(layout::triggers_dir(&session_dir)).0 > 0
}

fn enabled_binding(home: &Path, session_id: &str) -> bool {
  match enabled_bound_sessions(home) {
    Ok(bound) => bound.contains(session_id),
    Err(error) => {
      tracing::debug!(error = %error, "reply_deadline_cron_read_failed");
      false
    }
  }
}

#[cfg(test)]
mod tests {
  use charliebot_store::metadata::UtcDateTime;
  use charliebot_store::trigger_files::{PendingTrigger, TriggerStatus};

  use super::*;

  /// The fixed "today" the table tests resolve dates against: 2026-12-20.
  fn today() -> Zoned {
    "2026-12-20T12:00:00[UTC]".parse().unwrap()
  }

  fn hint_for(text: &str) -> Option<String> {
    let home = tempfile::tempdir().unwrap();
    hint_on(home.path(), "session", text, today())
  }

  #[test]
  fn each_date_form_names_its_date() {
    for (text, date) in [
      ("done by 2026-12-25", "2026-12-25"),
      ("done by 12 月 25 日", "2026-12-25"),
      ("done by 12月25日", "2026-12-25"),
      ("done by 2026 年 12 月 25 日", "2026-12-25"),
      ("done by Dec 25", "2026-12-25"),
      ("done by December 25, 2026", "2026-12-25"),
    ] {
      let hint = hint_for(text).unwrap_or_else(|| panic!("{text} gives no hint"));
      assert!(hint.contains(date), "{text}: {hint}");
      assert!(hint.contains("scheduled task"), "{text}: {hint}");
      assert!(!hint.contains("charliebot session trigger"), "{text}: {hint}");
    }
  }

  #[test]
  fn a_past_date_today_and_tomorrow_give_no_hint() {
    for text in [
      "done by 2020-01-09",
      "done by 2026-12-20",
      "done by 2026-12-21",
      "done by Dec 21",
      "done by 12月21日",
      "done by 2026 年 12 月 21 日",
      "no date here",
    ] {
      assert_eq!(hint_for(text), None, "{text}");
    }
  }

  #[test]
  fn the_day_after_tomorrow_hints() {
    for text in ["done by 2026-12-22", "done by Dec 22", "done by 12月22日"] {
      let hint = hint_for(text).unwrap_or_else(|| panic!("{text} gives no hint"));
      assert!(hint.contains("2026-12-22"), "{text}: {hint}");
    }
  }

  #[test]
  fn a_yearless_date_counts_only_within_90_days() {
    // 2026-12-20 + 90 days is 2027-03-20: 3月20日 resolves to it and hints, 3月21日 to 91 days out and does not.
    let hint = hint_for("done by 3月20日").unwrap();
    assert!(hint.contains("2027-03-20"), "{hint}");
    assert!(hint_for("done by Mar 20").is_some());
    assert_eq!(hint_for("done by 3月21日"), None);
    assert_eq!(hint_for("done by Mar 21"), None);
    // A past date without a year reads as its next occurrence, which is beyond the horizon.
    assert_eq!(hint_for("done by Dec 1"), None);
    assert_eq!(hint_for("done by 12月1日"), None);
    // A leap day two years out is its next occurrence but far beyond 90 days.
    assert_eq!(hint_for("done by 2月29日"), None);
  }

  #[test]
  fn a_date_with_a_year_keeps_no_horizon() {
    // 2027-03-26 is 96 days after today: past the yearless horizon, a year still counts it.
    let hint = hint_for("done by 2027-03-26").unwrap();
    assert!(hint.contains("2027-03-26"), "{hint}");
    let hint = hint_for("done by March 26, 2027").unwrap();
    assert!(hint.contains("2027-03-26"), "{hint}");
  }

  #[test]
  fn dates_inside_code_links_urls_and_quotes_do_not_count() {
    for text in [
      "run `charliebot web reply --file 2027-01-09.txt`",
      "```\n2027-01-09\n```",
      "see [2027-01-09](https://example.com)",
      "see [the note](https://example.com/2027-01-09) for it",
      "see https://example.com/d/2027-01-09 for it",
      "see www.example.com/d/2027-01-09 for it",
      "> quoted 2027-01-09\nbody text",
      "> quoted\n> 1月9日",
    ] {
      assert_eq!(hint_for(text), None, "{text}");
    }
    // A date outside the exclusion still counts beside it.
    assert!(hint_for("see https://example.com/x and reply by 2026-12-25").is_some());
  }

  #[test]
  fn a_pending_trigger_or_an_enabled_bound_task_covers_the_date() {
    let home = tempfile::tempdir().unwrap();
    let session_dir = config::sessions_dir_in(home.path()).join("session");
    std::fs::create_dir_all(&session_dir).unwrap();
    let trigger = PendingTrigger {
      delegate: None,
      delegate_claimed_at: None,
      id: trigger_files::fresh_uuid(),
      session_id: "session".to_string(),
      fire_at: UtcDateTime::parse("2026-12-24T00:00:00Z").unwrap(),
      message: "check".to_string(),
      created_at: UtcDateTime::parse("2026-12-20T00:00:00Z").unwrap(),
      status: TriggerStatus::Pending,
      fired_at: None,
      watch_targets: Vec::new(),
      fire_reason: None,
      renewed_at: Vec::new(),
    };
    trigger_files::write_trigger(&session_dir, &trigger).unwrap();
    assert_eq!(hint_on(home.path(), "session", "done by 2026-12-25", today()), None);

    // A disabled bound task does not cover; an enabled one does.
    let cron = home.path().join("config.d").join("cron.d");
    std::fs::create_dir_all(&cron).unwrap();
    std::fs::write(
      cron.join("paused.yaml"),
      "cron: 0 9 * * *\nsession_id: other\nenabled: false\n",
    )
    .unwrap();
    assert!(hint_on(home.path(), "other", "done by 2026-12-25", today()).is_some());
    std::fs::write(cron.join("bound.yaml"), "cron: 0 9 * * *\nsession_id: other\nenabled: true\n")
      .unwrap();
    assert_eq!(hint_on(home.path(), "other", "done by 2026-12-25", today()), None);
  }
}
