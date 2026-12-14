//! The UTC timestamp value type that session metadata, run records and backend usage panels carry, and the reader of
//! a stored stamp's text.
//!
//! The store writes these timestamps into session files, and a backend builds and reads them in its usage panel, so
//! the type sits in the foundation both sides already depend on. `UtcDateTime::parse` reads the form the store writes,
//! and `instant_of_stamp` reads the wider ISO 8601 grammar a session file may carry.

use std::fmt::{self, Display, Formatter};

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use time::error::Parse;
use time::format_description::well_known::Rfc3339;
use time::{Date, Month, OffsetDateTime, PrimitiveDateTime, Time, UtcOffset};

/// Datetime stored as UTC with a `Z` suffix and microsecond format.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct UtcDateTime(OffsetDateTime);

impl UtcDateTime {
  /// Return the current UTC time, truncated to microseconds.
  pub fn now() -> Self {
    let now = OffsetDateTime::now_utc();
    let nanos = (now.nanosecond() / 1_000) * 1_000;
    Self(now.replace_nanosecond(nanos).expect("a microsecond fits in the current second"))
  }

  /// Parse an ISO 8601 datetime; treat an offset-less value as UTC.
  pub fn parse(value: &str) -> Result<Self, Parse> {
    let normalized = value.replace(' ', "T");
    let time_part = normalized.split_once('T').map_or("", |(_, time)| time);
    let has_offset = time_part.contains('+') || time_part.contains('-');
    let with_utc =
      if normalized.ends_with('Z') || has_offset { normalized } else { format!("{normalized}Z") };
    OffsetDateTime::parse(&with_utc, &Rfc3339)
      .map(|datetime| Self(datetime.to_offset(UtcOffset::UTC)))
  }

  /// Render the UTC datetime with microsecond precision.
  pub fn to_str(self) -> String {
    let value = self.0.to_offset(UtcOffset::UTC);
    let base = format!(
      "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
      value.year(),
      u8::from(value.month()),
      value.day(),
      value.hour(),
      value.minute(),
      value.second()
    );
    let microseconds = value.microsecond();
    if microseconds == 0 { format!("{base}Z") } else { format!("{base}.{microseconds:06}Z") }
  }

  /// Render the same UTC instant with a `+00:00` suffix.
  pub fn to_isoformat_text(self) -> String {
    format!("{}+00:00", self.to_str().trim_end_matches('Z'))
  }

  /// Return the underlying UTC instant.
  pub fn into_inner(self) -> OffsetDateTime {
    self.0
  }
}

impl From<OffsetDateTime> for UtcDateTime {
  /// Wrap one instant, normalized to UTC as the stored form is.
  fn from(value: OffsetDateTime) -> Self {
    Self(value.to_offset(UtcOffset::UTC))
  }
}

impl Serialize for UtcDateTime {
  fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
  where
    S: Serializer,
  {
    serializer.serialize_str(&self.to_str())
  }
}

impl<'de> Deserialize<'de> for UtcDateTime {
  fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
  where
    D: Deserializer<'de>,
  {
    let value = String::deserialize(deserializer)?;
    Self::parse(&value).map_err(serde::de::Error::custom)
  }
}

impl Display for UtcDateTime {
  fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
    f.write_str(&self.to_str())
  }
}

/// The instant a stored stamp names, read in the wider ISO 8601 grammar a session file may carry, or None where the
/// grammar refuses (`instant_of_stamp`).
///
/// A calendar date is `YYYY-MM-DD` or `YYYYMMDD`, and one separator character may follow it before a time. The time is
/// `HH`, `HH:MM` or `HH:MM:SS`, or the basic `HHMM` and `HHMMSS`, with an optional `.` or `,` fraction of any length,
/// read to microseconds. An offset is `Z`, `±HH`, `±HHMM` or `±HH:MM`, with optional seconds, and a value that names
/// no offset reads as UTC. Hour 24 at zero minutes is the next day's midnight.
///
/// Three parts of the ISO grammar this parser refuses: ISO week dates, a stray final character after the seconds, and
/// a fraction of a second in an offset, which `UtcOffset` cannot hold.
pub fn instant_of_stamp(text: &str) -> Option<OffsetDateTime> {
  if !text.is_ascii() {
    return None;
  }
  let bytes = text.as_bytes();
  // A dash at index 4 makes the date 10 characters (`YYYY-MM-DD`), and anything else 8 (`YYYYMMDD`).
  let date_len = if bytes.get(4) == Some(&b'-') { 10 } else { 8 };
  let date = calendar_date(bytes.get(..date_len)?)?;
  let (date, time, offset) = match bytes.len() - date_len {
    0 => (date, Time::MIDNIGHT, UtcOffset::UTC),
    // One character after the date is a separator with no time after it.
    1 => return None,
    _ => {
      let ((hour, minute, second, microsecond), offset) = time_and_offset(&bytes[date_len + 1..])?;
      let (date, hour) = match hour {
        24 if (minute, second, microsecond) == (0, 0, 0) => (date.next_day()?, 0),
        _ => (date, hour),
      };
      (
        date,
        Time::from_hms_micro(hour, minute, second, microsecond).ok()?,
        offset.unwrap_or(UtcOffset::UTC),
      )
    }
  };
  Some(PrimitiveDateTime::new(date, time).assume_offset(offset))
}

/// `YYYY-MM-DD` or `YYYYMMDD`: a year from 1 and a day that the calendar has.
fn calendar_date(text: &[u8]) -> Option<Date> {
  let (year, month, day) = if text.len() == 10 {
    if text[7] != b'-' {
      return None;
    }
    (digits(&text[..4])?, digits(&text[5..7])?, digits(&text[8..])?)
  } else {
    (digits(&text[..4])?, digits(&text[4..6])?, digits(&text[6..8])?)
  };
  if year == 0 {
    return None;
  }
  let month = Month::try_from(u8::try_from(month).ok()?).ok()?;
  Date::from_calendar_date(i32::try_from(year).ok()?, month, u8::try_from(day).ok()?).ok()
}

/// The clock fields of a time, and the offset it names. The offset starts at the first `-`, else the first `+`, else
/// at the `Z` that must end the text.
fn time_and_offset(text: &[u8]) -> Option<(ClockFields, Option<UtcOffset>)> {
  let marker = b"-+Z".iter().find_map(|sign| text.iter().position(|byte| byte == sign));
  match marker {
    None => Some((clock(text)?, None)),
    Some(index) if text[index] == b'Z' => {
      if index + 1 != text.len() {
        return None;
      }
      Some((clock(&text[..index])?, Some(UtcOffset::UTC)))
    }
    Some(index) => Some((clock(&text[..index])?, Some(offset(text[index], &text[index + 1..])?))),
  }
}

/// `±HH[[:]MM[[:]SS]]`: a whole offset under a day. The fields add up, so a minute or second value of 60 still parses
/// and carries into the offset.
fn offset(sign: u8, text: &[u8]) -> Option<UtcOffset> {
  let (hour, minute, second, microsecond) = clock(text)?;
  if microsecond != 0 {
    return None;
  }
  let seconds = i32::from(hour) * 3600 + i32::from(minute) * 60 + i32::from(second);
  if seconds >= 86_400 {
    return None;
  }
  UtcOffset::from_whole_seconds(if sign == b'-' { -seconds } else { seconds }).ok()
}

/// `HH[:MM[:SS]]` or `HHMM[SS]` with one separator kind throughout, then an optional `.` or `,` fraction after the
/// seconds.
fn clock(text: &[u8]) -> Option<ClockFields> {
  let mut fields = [0u8; 3];
  let mut pos = 0;
  let mut colon = false;
  let indexed_fields = fields.iter_mut().enumerate();
  for (index, field) in indexed_fields {
    *field = two_digits(text.get(pos..)?)?;
    pos += 2;
    if pos == text.len() || index == 2 {
      break;
    }
    if index == 0 {
      colon = text[pos] == b':';
    }
    if colon {
      if text[pos] != b':' {
        return None;
      }
      pos += 1;
    }
  }
  let microsecond = match text.get(pos..)? {
    [] => 0,
    [separator, fraction @ ..] if matches!(*separator, b'.' | b',') => fraction_micro(fraction)?,
    _ => return None,
  };
  Some((fields[0], fields[1], fields[2], microsecond))
}

/// Hour, minute, second and microsecond, as `clock` reads them.
type ClockFields = (u8, u8, u8, u32);

/// The first six digits of a fraction, as microseconds. Every character of the fraction must be a digit, and at least
/// one must exist.
fn fraction_micro(fraction: &[u8]) -> Option<u32> {
  if !fraction.iter().all(u8::is_ascii_digit) {
    return None;
  }
  let kept = &fraction[..fraction.len().min(6)];
  let value = digits(kept)?;
  Some(value * 10u32.pow((6 - kept.len()) as u32))
}

/// Exactly two ASCII digits at the start of `text`.
fn two_digits(text: &[u8]) -> Option<u8> {
  match text {
    [tens @ b'0'..=b'9', ones @ b'0'..=b'9', ..] => Some((tens - b'0') * 10 + (ones - b'0')),
    _ => None,
  }
}

/// A non-empty run of ASCII digits, as its value.
fn digits(text: &[u8]) -> Option<u32> {
  if text.is_empty() || !text.iter().all(u8::is_ascii_digit) {
    return None;
  }
  Some(text.iter().fold(0, |value, &digit| value * 10 + u32::from(digit - b'0')))
}

#[cfg(test)]
mod tests {
  use time::format_description::well_known::Rfc3339;

  use super::{OffsetDateTime, UtcDateTime, UtcOffset, instant_of_stamp};

  /// The instant that an RFC 3339 text names, in UTC.
  fn at(text: &str) -> OffsetDateTime {
    OffsetDateTime::parse(text, &Rfc3339)
      .expect("the expected instant is RFC 3339")
      .to_offset(UtcOffset::UTC)
  }

  #[test]
  fn the_stored_form_keeps_microseconds_and_omits_a_zero_fraction() {
    let whole = UtcDateTime::parse("2026-11-03T09:53:21Z").expect("a whole second parses");
    assert_eq!(whole.to_str(), "2026-11-03T09:53:21Z");
    let fractional =
      UtcDateTime::parse("2026-11-03T09:53:21.751733Z").expect("a microsecond value parses");
    assert_eq!(fractional.to_str(), "2026-11-03T09:53:21.751733Z");
  }

  #[test]
  fn an_offset_less_value_reads_as_utc_and_the_isoformat_text_reads_back() {
    let bare = UtcDateTime::parse("2026-11-03 09:53:21").expect("an offset-less value parses");
    assert_eq!(
      bare,
      UtcDateTime::parse("2026-11-03T09:53:21Z").expect("the same instant with a Z parses")
    );
    let fractional = UtcDateTime::parse("2026-11-03T09:53:21.5Z").expect("a fraction parses");
    assert_eq!(fractional.to_isoformat_text(), "2026-11-03T09:53:21.500000+00:00");
    assert_eq!(
      UtcDateTime::parse(&fractional.to_isoformat_text()).expect("the text parses back"),
      fractional
    );
  }

  #[test]
  fn naive_and_offset_values_are_read_as_recorded() {
    assert_eq!(instant_of_stamp("2026-08-05T12:00:00+00:00"), Some(at("2026-08-05T12:00:00Z")));
    assert_eq!(instant_of_stamp("2026-08-05T12:00:00"), Some(at("2026-08-05T12:00:00Z")));
    assert_eq!(instant_of_stamp("2026-08-05T12:00:00+09:00"), Some(at("2026-08-05T03:00:00Z")));
    assert_eq!(instant_of_stamp("2026-08-05T12:00:00.5+05:30"), Some(at("2026-08-05T06:30:00.5Z")));
  }

  #[test]
  fn date_only_and_basic_forms_are_read_as_recorded() {
    assert_eq!(instant_of_stamp("2026-08-05"), Some(at("2026-08-05T00:00:00Z")));
    assert_eq!(instant_of_stamp("20260805"), Some(at("2026-08-05T00:00:00Z")));
    assert_eq!(instant_of_stamp("20260805T120000.5Z"), Some(at("2026-08-05T12:00:00.5Z")));
    assert_eq!(instant_of_stamp("2026-08-05T12:00"), Some(at("2026-08-05T12:00:00Z")));
    assert_eq!(instant_of_stamp("2026-08-05T12:00:00+0530"), Some(at("2026-08-05T06:30:00Z")));
  }

  #[test]
  fn hour_24_is_the_next_day_and_the_calendar_is_checked() {
    assert_eq!(instant_of_stamp("2026-08-05T24:00:00Z"), Some(at("2026-08-06T00:00:00Z")));
    assert_eq!(instant_of_stamp("2026-12-31T24:00"), Some(at("2027-01-01T00:00:00Z")));
    assert_eq!(instant_of_stamp("2026-08-05T24:00:01"), None);
    assert_eq!(instant_of_stamp("2026-02-29T12:00"), None);
    assert_eq!(instant_of_stamp("2024-02-29T12:00"), Some(at("2024-02-29T12:00:00Z")));
    assert_eq!(instant_of_stamp("0000-01-01"), None);
  }

  #[test]
  fn malformed_text_is_refused_as_recorded() {
    for text in [
      "",
      "abc",
      "2026",
      "2026-08",
      "2026-8-5",
      "2026-08-05T",
      "2026-08-05 ",
      "2026-08-05T12:0",
      "2026-08-05T1",
      "2026-08-05T12:00:00.",
      "2026-08-05T12:00:00.,5",
      "2026-08-05T12:00:00+",
      "2026-08-05T12:00:00+0",
      "2026-08-05T12:00:00+24:00",
      "2026-08-05T12:00:00Z+00:00",
      "2026-08-05T12:00:00+00:00Z",
      "+123-08-05",
      "2026-0_8-05",
      "2026-08-05T23:59:60",
      "2026-08-05T12:60",
      "2026-08-05T12:00:00.5.5",
      "20260805.0",
      "\u{3000}2026-08-05",
    ] {
      assert_eq!(instant_of_stamp(text), None, "{text:?} must not parse");
    }
  }

  #[test]
  fn fractions_keep_six_digits_and_offsets_keep_their_seconds() {
    assert_eq!(
      instant_of_stamp("2026-08-05T12:00:00.1234567+00:00"),
      Some(at("2026-08-05T12:00:00.123456Z"))
    );
    assert_eq!(instant_of_stamp("2026-08-05T12:00:00,5Z"), Some(at("2026-08-05T12:00:00.5Z")));
    assert_eq!(instant_of_stamp("2026-08-05T12:00:00-23:59:59"), Some(at("2026-08-06T11:59:59Z")));
  }

  #[test]
  fn week_dates_read_as_none() {
    assert_eq!(instant_of_stamp("2026-W32-3"), None);
    assert_eq!(instant_of_stamp("2026W323"), None);
  }
}
