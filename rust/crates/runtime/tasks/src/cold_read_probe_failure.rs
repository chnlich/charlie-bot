//! Narrow provider-error recognition and reset-time parsing for cold-read probe answers.

use std::time::Duration;

use charliebot_store::metadata::UtcDateTime;

const QUOTA_ERROR_SENTENCE: &str = "Individual quota reached";
const UPGRADE_SENTENCE: &str = "Please upgrade your subscription to increase your limits";

pub(super) fn is_standalone_quota_error(answer: &str) -> bool {
  let answer = strip_warning_prefix(answer.trim());
  let Some(answer) = take_sentence(answer, QUOTA_ERROR_SENTENCE) else {
    return false;
  };
  let Some(answer) = take_sentence(answer, UPGRADE_SENTENCE) else {
    return false;
  };
  let Some(reset_text) = reset_duration_text(answer) else {
    return false;
  };
  let Some((_, trailing)) = parse_duration_prefix(reset_text) else {
    return false;
  };

  matches!(trailing.trim(), "" | "." | "!" | "?" | "。" | "！" | "？")
}

pub(super) fn parse_reset_duration(text: &str) -> Option<Duration> {
  let reset_text = reset_duration_text(text)?;
  let (duration, _) = parse_duration_prefix(reset_text)?;
  (duration.as_secs() > 0).then_some(duration)
}

pub(super) fn resets_at(text: &str, now: UtcDateTime) -> Option<UtcDateTime> {
  let duration = parse_reset_duration(text)?;
  let seconds = i64::try_from(duration.as_secs()).ok()?;
  now.into_inner().checked_add(time::Duration::seconds(seconds)).map(UtcDateTime::from)
}

fn strip_warning_prefix(mut answer: &str) -> &str {
  loop {
    answer = answer.trim_start();
    if let Some(rest) = answer.strip_prefix("⚠️").or_else(|| answer.strip_prefix('⚠')) {
      answer = rest;
      continue;
    }
    if let Some(rest) = answer.get(..8).filter(|prefix| prefix.eq_ignore_ascii_case("warning:")) {
      answer = &answer[rest.len()..];
      continue;
    }
    return answer;
  }
}

fn take_sentence<'a>(text: &'a str, expected: &str) -> Option<&'a str> {
  let (sentence, remainder) = text.trim_start().split_once('.')?;
  sentence.trim().eq_ignore_ascii_case(expected).then_some(remainder.trim_start())
}

fn reset_duration_text(text: &str) -> Option<&str> {
  let lowercase = text.to_ascii_lowercase();
  for (start, _) in lowercase.match_indices("resets") {
    if text[..start].chars().next_back().is_some_and(|character| character.is_ascii_alphanumeric() || character == '_')
    {
      continue;
    }

    let after_resets = text.get(start + "resets".len()..)?.trim_start();
    if !after_resets.get(..2).is_some_and(|word| word.eq_ignore_ascii_case("in")) {
      continue;
    }
    let after_in = after_resets.get(2..)?;
    if !after_in.chars().next().is_some_and(char::is_whitespace) {
      continue;
    }
    return Some(after_in.trim_start());
  }
  None
}

fn parse_duration_prefix(text: &str) -> Option<(Duration, &str)> {
  let bytes = text.as_bytes();
  let mut cursor = 0;
  let mut total_seconds = 0_u64;
  let mut last_unit_rank = u8::MAX;

  loop {
    cursor = skip_whitespace(text, cursor);
    let number_start = cursor;
    while bytes.get(cursor).is_some_and(u8::is_ascii_digit) {
      cursor += 1;
    }
    if cursor == number_start {
      return None;
    }
    let amount = text.get(number_start..cursor)?.parse::<u64>().ok()?;
    cursor = skip_whitespace(text, cursor);
    let unit = bytes.get(cursor)?.to_ascii_lowercase();
    let (unit_rank, unit_seconds) = match unit {
      b'd' => (4, 86_400),
      b'h' => (3, 3_600),
      b'm' => (2, 60),
      b's' => (1, 1),
      _ => return None,
    };
    if unit_rank >= last_unit_rank {
      return None;
    }
    total_seconds = total_seconds.checked_add(amount.checked_mul(unit_seconds)?)?;
    last_unit_rank = unit_rank;
    cursor += 1;

    match text.get(cursor..)?.chars().next() {
      None => return Some((Duration::from_secs(total_seconds), &text[cursor..])),
      Some(character) if character.is_ascii_digit() => continue,
      Some(character) if character.is_whitespace() => {
        let next = skip_whitespace(text, cursor);
        if bytes.get(next).is_some_and(u8::is_ascii_digit) {
          cursor = next;
          continue;
        }
        return Some((Duration::from_secs(total_seconds), &text[cursor..]));
      }
      Some(character) if character.is_ascii_alphabetic() || character == '_' => return None,
      Some(_) => return Some((Duration::from_secs(total_seconds), &text[cursor..])),
    }
  }
}

fn skip_whitespace(text: &str, mut cursor: usize) -> usize {
  while let Some(character) = text.get(cursor..).and_then(|tail| tail.chars().next()) {
    if !character.is_whitespace() {
      break;
    }
    cursor += character.len_utf8();
  }
  cursor
}
