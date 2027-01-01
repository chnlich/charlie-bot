//! The one provider-refusal classifier: the error text a backend, judge, or probe call returns is sorted here into a
//! member failure and the reset time it states. Every record site — the backend pool, the tool-less pool, the failure
//! triage judge, the autonamer, and the cold-read probe — asks this module, so one text sorts the same way everywhere
//! and every caller that records a failure carries the `resets_at` the text states.
//!
//! The classes map onto [`MemberFailure`]'s on-disk values without a new variant: a spent quota or rate limit, a
//! policy or ban refusal, an authentication or model-access refusal (which includes a pool-exclusion "not selectable"
//! line), and anything else.

use std::sync::LazyLock;
use std::time::Duration;

use charliebot_services::backend::MemberFailure;
use charliebot_store::metadata::UtcDateTime;
use regex::{Captures, Regex};
use time::format_description::well_known::{Rfc2822, Rfc3339};
use time::{Date, Month, OffsetDateTime, Time, UtcOffset};

use crate::temporary_unavailable::is_temporary_unavailable_error;

/// The `(at [Mon DD] HH:MM UTC)` clock a Devin reset states after its duration.
static ABSOLUTE_RESET_RE: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"(?i)^\s*\(at\s+(?:([A-Za-z]{3})\s+(\d{1,2})\s+)?(\d{2}):(\d{2})\s+UTC\)")
    .expect("the absolute reset pattern is valid")
});

/// How many automatic retries one input gets, so an input runs at most four times. An in-session wait for a rate limit
/// counts its waits in a row against the same number, except a run on its own, which counts them against
/// [`MAX_WAITS_ALONE`].
pub const MAX_AUTOMATIC_RETRIES: usize = 3;
/// The most rate-limit waits in a row a run on its own takes before the next refusal ends its turn. A run on its own
/// has no other pool member that could take its input, so its session keeps the conversation through a long streak of
/// refusals; an answered prompt or inference starts the count again, as for every run.
pub const MAX_WAITS_ALONE: usize = 12;
/// The longest stated reset that a caller waits out. A session's next message waits behind the retry, so a longer
/// reset takes the failure path. A waiting turn writes no output, so this wait plus a driver's margin
/// must stay below `TURN_SILENCE_LIMIT` (`transport/silence.rs`), or the silence check ends the turn. A run on its own
/// waits out [`MAX_WAIT_ALONE`] instead: no other pool member can take its input, so it holds the conversation until
/// the free model's hourly reset.
pub const MAX_WAIT: Duration = Duration::from_secs(5 * 60);
/// The longest stated reset a run on its own waits out in its session. With the driver's jitter of up to a minute the
/// wait stays below `TURN_SILENCE_LIMIT` (`transport/silence.rs`).
pub const MAX_WAIT_ALONE: Duration = Duration::from_secs(55 * 60);

const BUDGET_EXCEEDED_PATTERN: &str = "budget has been exceeded";
/// The gateway's spent user budget, `ExceededBudget: ... over budget`, which can arrive with status 400 or 422.
const EXCEEDED_BUDGET_PATTERN: &str = "exceededbudget:";

/// Error substrings that mark a backend as out of quota. The aigw gateway's `402 Insufficient Balance` text is one.
pub const QUOTA_ERROR_PATTERNS: &[&str] = &[
  "quota exhausted",
  "quota exceeded",
  "insufficient quota",
  "over quota",
  "rate limit exceeded",
  "rate limit reached",
  "rate limit rejected",
  "rate-limit exceeded",
  "rate-limit reached",
  "rate-limit rejected",
  "rate_limited",
  "rate_limit_error",
  "rate limited",
  "too many requests",
  "resource_exhausted",
  "429",
  "out of token",
  "out-of-token",
  "out of credits",
  "insufficient tokens",
  "insufficient balance",
  "credits balance is too low",
  "tokens exhausted",
  "quota",
  "rate limit",
  "usage limit",
  BUDGET_EXCEEDED_PATTERN,
  EXCEEDED_BUDGET_PATTERN,
  "hit your spend cap",
  "reached free model rate limit",
  "quota reached",
];

/// The state of a member that no slot names a reason for. A call that ends on it counts as
/// refused access.
pub const NOT_SELECTABLE: &str = "not selectable";

/// Error substrings that mark a member refusing access: Claude Code's authentication-failure marker, the gateway's
/// model-access refusal, and a pool's own exclusion of the member.
pub const ACCESS_REFUSED_PATTERNS: &[&str] =
  &["failed to authenticate", "not allowed to access model", NOT_SELECTABLE];

/// Error substrings that mark a policy, ban, or plan refusal: the model route's terms-of-use refusal, an abusive-traffic
/// or free-tier restriction, and an account suspension or ban.
const POLICY_REFUSAL_PATTERNS: &[&str] = &[
  "terms of use and policies",
  "abusive traffic",
  "free tier can only be used",
  "has been banned",
  "has been suspended",
  "account is banned",
  "account was banned",
  "account suspension",
];

/// The refusal class of one error text and the reset time the text states, when it states one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProviderRefusal {
  pub failure: MemberFailure,
  pub resets_at: Option<UtcDateTime>,
}

/// Sort one member failure from a launch verdict and its text. A stated quota verdict decides first. A spent quota
/// text comes next. A model route's policy refusal follows, so its authentication-shaped line does not sort as a login
/// failure. A refusal of authentication or model access comes after it. Anything else is other. A text that matches both
/// a quota error and an access refusal is a quota failure, because the quota check runs first.
pub fn classify(text: &str, quota_exhausted: Option<bool>, now: UtcDateTime) -> ProviderRefusal {
  let failure = if quota_exhausted == Some(true) || is_spent_quota_error(text) {
    MemberFailure::Quota
  } else if is_policy_refusal_error(text) {
    MemberFailure::PolicyRefused
  } else if is_access_refused_error(text) {
    MemberFailure::AccessRefused
  } else {
    MemberFailure::Other
  };
  ProviderRefusal { failure, resets_at: resets_at(text, now) }
}

/// Sort one member failure from a launch verdict and its text, without reading a reset time. The pool's classification
/// entry point; [`classify`] is the form that also carries `resets_at` for the failure record.
pub fn classify_failure(text: &str, quota_exhausted: Option<bool>) -> MemberFailure {
  classify(text, quota_exhausted, UtcDateTime::now()).failure
}

/// The quota substrings that name the limit with no error context of their own. A bare "quota", "rate limit", or
/// "usage limit" in content is a mention, not a provider refusal, so [`bare_answer_refusal`] asks a quota verdict
/// for a stronger signal: a stated reset time or a quota phrase that carries error context.
const QUOTA_KEYWORD_PATTERNS: &[&str] = &["quota", "rate limit", "usage limit"];

/// Return whether an error string contains a known quota error substring. A bare status code matches only as a whole
/// token: a request id carries the same digits, and a request error that names one must fail fast.
pub fn is_quota_error(text: &str) -> bool {
  let lowered = text.to_lowercase();
  QUOTA_ERROR_PATTERNS.iter().any(|pattern| quota_pattern_matches(&lowered, pattern))
}

/// Whether an error text is the gateway's refusal of a spent budget.
pub fn is_budget_refusal(text: &str) -> bool {
  let lowered = text.to_lowercase();
  [BUDGET_EXCEEDED_PATTERN, EXCEEDED_BUDGET_PATTERN].iter().any(|pattern| lowered.contains(pattern))
}

/// Whether `pattern` occurs in the already-lowercased `text`: a bare status code matches only as a whole token, any
/// other pattern as a substring.
fn quota_pattern_matches(lowered: &str, pattern: &str) -> bool {
  if pattern.bytes().all(|byte| byte.is_ascii_digit()) {
    contains_token(lowered, pattern)
  } else {
    lowered.contains(pattern)
  }
}

/// Whether the already-lowercased `text` carries a quota phrase with error context of its own — every quota pattern
/// but the bare limit nouns of [`QUOTA_KEYWORD_PATTERNS`].
fn has_strong_quota_signal(lowered: &str) -> bool {
  QUOTA_ERROR_PATTERNS.iter().any(|pattern| {
    !QUOTA_KEYWORD_PATTERNS.contains(pattern) && quota_pattern_matches(lowered, pattern)
  })
}

/// Whether `token` occurs in `text` with no letter, digit or underscore on either side.
fn contains_token(text: &str, token: &str) -> bool {
  let is_word = |character: char| character.is_alphanumeric() || character == '_';
  text.match_indices(token).any(|(start, _)| {
    !text[..start].chars().next_back().is_some_and(is_word)
      && !text[start + token.len()..].chars().next().is_some_and(is_word)
  })
}

/// Return whether an error text marks a spent quota rather than a temporary failure. This is the one verdict that
/// manager turns and worker runs share: a quota substring matches and no temporary-failure substring does.
pub fn is_spent_quota_error(text: &str) -> bool {
  is_quota_error(text) && !is_temporary_unavailable_error(text)
}

/// Whether an error text is a policy, ban, or plan refusal.
pub fn is_policy_refusal_error(text: &str) -> bool {
  let lowered = text.to_lowercase();
  POLICY_REFUSAL_PATTERNS.iter().any(|pattern| lowered.contains(pattern))
}

/// Return whether an error text marks an authentication or model-access refusal, or a pool's exclusion of the member.
/// A `401` or `403` counts only as the status an `API Error` line states, so `400 Bad Request` and a request id that
/// carries the same digits never match.
pub fn is_access_refused_error(text: &str) -> bool {
  let lowered = text.to_lowercase();
  ACCESS_REFUSED_PATTERNS.iter().any(|pattern| lowered.contains(pattern))
    || lowered.lines().any(|line| matches!(api_error_status(line), Some("401" | "403")))
}

/// The status code that the first `API Error` on a line states: the first alphanumeric run after the marker.
fn api_error_status(line: &str) -> Option<&str> {
  let after = line.split_once("api error")?.1;
  let status = after.trim_start_matches(|character: char| !character.is_alphanumeric());
  status.split(|character: char| !character.is_alphanumeric()).next()
}

/// A reset a text states: the wait it gives and the instant the wait ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatedReset {
  pub after: Duration,
  pub resets_at: OffsetDateTime,
}

/// The reset time `text` states, or `None` when it states none. See [`stated_reset`] for the spellings it reads.
pub fn resets_at(text: &str, now: UtcDateTime) -> Option<UtcDateTime> {
  stated_reset(text, now.into_inner()).map(|reset| UtcDateTime::from(reset.resets_at))
}

/// The reset `text` states, measured from `now`, or `None` when it states none. Four spellings count, in this order:
/// a `Retry-After` header's seconds; a `Retry-After` header's HTTP-date (RFC 2822) or ISO-8601 timestamp (RFC 3339)
/// after `now`; a `Resets in` / `reset in` duration, with an optional `(at [Mon DD] HH:MM UTC)` clock that names the
/// instant the wait ends. A zero duration states no reset without a clock; with one, the clock names the instant
/// and the wait is the time left until it, never negative.
pub fn stated_reset(text: &str, now: OffsetDateTime) -> Option<StatedReset> {
  if let Some(reset) = retry_after_reset(text, now) {
    return Some(reset);
  }
  let (after, trailing) = reset_duration_span(text)?;
  let resets_at = match ABSOLUTE_RESET_RE.captures(trailing) {
    Some(captures) => absolute_reset(&captures, now, after)?,
    // A zero duration names no reset of its own; the clock after it can still name one.
    None if after.is_zero() => return None,
    None => now.checked_add(time::Duration::try_from(after).ok()?)?,
  };
  // A zero duration's wait is the time its clock leaves, never negative.
  let after = if after.is_zero() {
    Duration::try_from(resets_at - now).unwrap_or(Duration::ZERO)
  } else {
    after
  };
  Some(StatedReset { after, resets_at })
}

/// The reset time a `Retry-After` header states. Its value is a count of seconds, or a timestamp after `now`; a
/// timestamp that is not in the future states no reset.
fn retry_after_reset(text: &str, now: OffsetDateTime) -> Option<StatedReset> {
  let lowercase = text.to_ascii_lowercase();
  for (start, _) in lowercase.match_indices("retry-after") {
    if text[..start].chars().next_back().is_some_and(|c| c.is_ascii_alphanumeric() || c == '_') {
      continue;
    }
    let Some(value) = text[start + "retry-after".len()..]
      .trim_start_matches(|c: char| c == ':' || c.is_whitespace())
      .lines()
      .next()
    else {
      continue;
    };
    if let Some(when) = retry_after_timestamp(value) {
      let remaining = when - now;
      if !remaining.is_positive() {
        return None;
      }
      return Some(StatedReset { after: Duration::try_from(remaining).ok()?, resets_at: when });
    }
    let digits: String = value.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
      continue;
    }
    let after = Duration::from_secs(digits.parse().ok()?);
    let resets_at = now.checked_add(time::Duration::try_from(after).ok()?)?;
    return Some(StatedReset { after, resets_at });
  }
  None
}

/// The timestamp a `Retry-After` value carries: an RFC 2822 HTTP-date for the whole value, or an RFC 3339 timestamp as
/// its first token.
fn retry_after_timestamp(value: &str) -> Option<OffsetDateTime> {
  if let Ok(when) = OffsetDateTime::parse(value.trim(), &Rfc2822) {
    return Some(when);
  }
  let token = value.split_whitespace().next()?;
  OffsetDateTime::parse(token, &Rfc3339).ok()
}

/// The instant a `(at [Mon DD] HH:MM UTC)` clock names. A dated clock takes the year nearest to the wait's end. A clock
/// with no date is its next occurrence: today, or tomorrow once its minute has passed. `None` when the clock is not a
/// valid time.
fn absolute_reset(
  captures: &Captures<'_>,
  now: OffsetDateTime,
  after: Duration,
) -> Option<OffsetDateTime> {
  let hour = captures.get(3)?.as_str().parse::<u8>().ok()?;
  let minute = captures.get(4)?.as_str().parse::<u8>().ok()?;
  let time = Time::from_hms(hour, minute, 0).ok()?;
  let Some(name) = captures.get(1) else {
    let today = now.to_offset(UtcOffset::UTC).date().with_time(time).assume_utc();
    let minute_passed = today + time::Duration::MINUTE <= now;
    return if minute_passed { today.checked_add(time::Duration::DAY) } else { Some(today) };
  };
  let month = month(name.as_str())?;
  let day = captures.get(2)?.as_str().parse::<u8>().ok()?;
  let expected = now.checked_add(time::Duration::try_from(after).ok()?)?;
  [now.year() - 1, now.year(), now.year() + 1]
    .into_iter()
    .filter_map(|year| {
      let date = Date::from_calendar_date(year, month, day).ok()?;
      Some(date.with_time(time).assume_utc())
    })
    .min_by_key(|candidate| (candidate.unix_timestamp() - expected.unix_timestamp()).abs())
}

fn month(name: &str) -> Option<Month> {
  match name.to_ascii_lowercase().as_str() {
    "jan" => Some(Month::January),
    "feb" => Some(Month::February),
    "mar" => Some(Month::March),
    "apr" => Some(Month::April),
    "may" => Some(Month::May),
    "jun" => Some(Month::June),
    "jul" => Some(Month::July),
    "aug" => Some(Month::August),
    "sep" => Some(Month::September),
    "oct" => Some(Month::October),
    "nov" => Some(Month::November),
    "dec" => Some(Month::December),
    _ => None,
  }
}

/// The reset duration `text` states after its `Resets in` (or word-boundary `resets`/`reset`) marker, with the text
/// that follows it. `None` when the text states no reset duration.
pub fn reset_duration_span(text: &str) -> Option<(Duration, &str)> {
  let reset_text = reset_duration_text(text)?;
  parse_duration_prefix(reset_text)
}

/// The text after a word-boundary `resets`/`reset` marker and its `in`, or `None`.
fn reset_duration_text(text: &str) -> Option<&str> {
  let lowercase = text.to_ascii_lowercase();
  for marker in ["resets", "reset"] {
    for (start, _) in lowercase.match_indices(marker) {
      if text[..start]
        .chars()
        .next_back()
        .is_some_and(|character| character.is_ascii_alphanumeric() || character == '_')
      {
        continue;
      }
      let after_marker = text.get(start + marker.len()..)?.trim_start();
      if !after_marker.get(..2).is_some_and(|word| word.eq_ignore_ascii_case("in")) {
        continue;
      }
      let after_in = after_marker.get(2..)?;
      if !after_in.chars().next().is_some_and(char::is_whitespace) {
        continue;
      }
      return Some(after_in.trim_start());
    }
  }
  None
}

/// Parse a leading `<number> <unit>` run (`1d 2h 3m 4s`, or the word forms `2 hours 3 minutes`, units strictly
/// descending) into a duration and the text after it. `None` when the text does not open with such a run.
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
    let unit_start = cursor;
    while bytes.get(cursor).is_some_and(u8::is_ascii_alphabetic) {
      cursor += 1;
    }
    let (unit_rank, unit_seconds) = duration_unit(text.get(unit_start..cursor)?)?;
    if unit_rank >= last_unit_rank {
      return None;
    }
    total_seconds = total_seconds.checked_add(amount.checked_mul(unit_seconds)?)?;
    last_unit_rank = unit_rank;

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
      Some('_') => return None,
      Some(_) => return Some((Duration::from_secs(total_seconds), &text[cursor..])),
    }
  }
}

/// The rank and seconds of one duration unit: `d`, `h`, `m` or `s` with its word forms, case-insensitively.
fn duration_unit(word: &str) -> Option<(u8, u64)> {
  match word.to_ascii_lowercase().as_str() {
    "d" | "day" | "days" => Some((4, 86_400)),
    "h" | "hr" | "hrs" | "hour" | "hours" => Some((3, 3_600)),
    "m" | "min" | "mins" | "minute" | "minutes" => Some((2, 60)),
    "s" | "sec" | "secs" | "second" | "seconds" => Some((1, 1)),
    _ => None,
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

/// The answer text with its leading warning markers (`⚠`, `⚠️`, `warning:`) stripped, as a bare provider refusal or
/// quota sentence carries them.
pub fn strip_warning_prefix(mut answer: &str) -> &str {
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

/// The refusal a bare provider answer carries, or `None` when the answer is structured content. A real cold-read or
/// verdict answer carries numbered questions, a verdict line, or a `RESULT:` trailer; a provider refusal returned as
/// the final answer (exit 0) is a bare blob of refusal text. This gate keeps a legitimate answer that happens to name
/// a quota from sorting as a backend fault: a quota verdict from a bare limit noun alone ("quota", "rate limit")
/// stays content, and so does any text with answer structure.
pub fn bare_answer_refusal(answer: &str) -> Option<ProviderRefusal> {
  let text = strip_warning_prefix(answer.trim());
  if text.is_empty() || has_answer_structure(text) {
    return None;
  }
  let refusal = classify(text, None, UtcDateTime::now());
  refusal.failure.availability_reason()?;
  if refusal.failure == MemberFailure::Quota
    && refusal.resets_at.is_none()
    && !has_strong_quota_signal(&text.to_lowercase())
  {
    return None;
  }
  Some(refusal)
}

/// Whether `text` carries the structure of a real answer: a `RESULT:` trailer, a `FAIL:`/`PASS:` verdict line, a
/// `word | claim | anchor | evidence` verdict line, or a numbered item line (`(N)`, `N.`, or `N)`).
fn has_answer_structure(text: &str) -> bool {
  text.lines().any(|line| {
    let line = line.trim();
    line.starts_with("RESULT:")
      || line.starts_with("FAIL:")
      || line.starts_with("PASS:")
      || line.contains(" | ")
      || numbered_item(line)
  })
}

/// Whether `line` opens with a numbered item marker: `(N)`, `N.`, or `N)`.
fn numbered_item(line: &str) -> bool {
  let body = line.strip_prefix('(').unwrap_or(line);
  let digits = body.bytes().take_while(|byte| byte.is_ascii_digit()).count();
  digits > 0 && matches!(body.as_bytes().get(digits), Some(b')') | Some(b'.'))
}

#[cfg(test)]
mod tests {
  use super::*;

  fn now() -> UtcDateTime {
    UtcDateTime::parse("2026-01-01T00:00:00Z").expect("fixed time parses")
  }

  #[test]
  fn quota_phrases_sort_as_quota() {
    for text in [
      "API Error: 402 quota exhausted",
      "error: rate limit reached, try again",
      "Reached free model rate limit. Resets in 2h",
      "quota reached for this account",
      "HTTP 429 too many requests",
      "Your workspace is out of credits. Ask your workspace owner to refill in order to continue.",
    ] {
      assert_eq!(classify(text, None, now()).failure, MemberFailure::Quota, "{text}");
    }
  }

  #[test]
  fn the_antigravity_credits_warning_sorts_as_quota() {
    for text in [
      "Your AI credits balance is too low to continue.",
      "\n⚠ Your AI credits balance is too low to continue.\n",
      "⚠️ Your AI credits balance is too low to continue.",
    ] {
      assert!(is_quota_error(text), "{text:?}");
      assert!(is_spent_quota_error(text), "{text:?}");
      assert_eq!(classify(text, None, now()).failure, MemberFailure::Quota, "{text:?}");
      assert!(bare_answer_refusal(text).is_some(), "{text:?}");
    }
    // Prose that mentions credits without the refusal phrase stays content.
    for text in [
      "the page explains how AI credits and balances work",
      "credits balance",
      "your credits are low",
    ] {
      assert!(!is_quota_error(text), "{text:?}");
      assert!(bare_answer_refusal(text).is_none(), "{text:?}");
    }
  }

  #[test]
  fn a_spent_gateway_budget_sorts_as_quota_at_any_status() {
    for text in [
      "API Error: Request rejected (429) · ExceededBudget: User=synthetic over budget. Spend=100.0275, Budget=100.0",
      "Budget has been exceeded! Current cost: 100.2, Max budget: 100.0",
      "API Error: 400 ExceededBudget: User=synthetic over budget. Spend=100.0275, Budget=100.0",
      "API Error: 422 ExceededBudget: User=synthetic over budget. Spend=100.0275, Budget=100.0",
    ] {
      assert_eq!(classify_failure(text, None), MemberFailure::Quota, "{text}");
    }
  }

  #[test]
  fn a_temporary_failure_is_not_a_spent_quota() {
    let text = "503 service unavailable: quota backend at capacity";
    assert!(!is_spent_quota_error(text));
    assert_ne!(classify(text, None, now()).failure, MemberFailure::Quota);
  }

  #[test]
  fn policy_ban_and_free_tier_phrases_sort_as_policy_refusals() {
    for text in [
      "Request rejected in accordance with our terms of use and policies.",
      "your traffic was flagged as abusive traffic",
      "The free tier can only be used for non-commercial purposes",
      "your account has been banned",
      "account suspension notice",
    ] {
      assert_eq!(classify(text, None, now()).failure, MemberFailure::PolicyRefused, "{text}");
    }
  }

  #[test]
  fn auth_access_and_pool_exclusion_phrases_sort_as_access_refused() {
    for text in [
      "Failed to authenticate. API Error: 401 OAuth token has expired",
      "API Error: 403 permission denied",
      "backend alpha is not selectable for this pool",
      "not allowed to access model gpt-5",
    ] {
      assert_eq!(classify(text, None, now()).failure, MemberFailure::AccessRefused, "{text}");
    }
    // A 400 or a request id carrying the digits is no access refusal.
    assert_eq!(
      classify("API Error: 400 Bad Request id=1403", None, now()).failure,
      MemberFailure::Other
    );
  }

  #[test]
  fn a_stated_quota_verdict_decides_first() {
    assert_eq!(classify("anything", Some(true), now()).failure, MemberFailure::Quota);
    assert_eq!(classify("anything", Some(false), now()).failure, MemberFailure::Other);
  }

  #[test]
  fn resets_in_and_retry_after_give_resets_at() {
    let reset = classify("Reached free model rate limit. Resets in 2h 30m", None, now());
    assert_eq!(reset.failure, MemberFailure::Quota);
    assert_eq!(reset.resets_at, Some(UtcDateTime::parse("2026-01-01T02:30:00Z").unwrap()));

    let retry = classify("HTTP 429\nRetry-After: 90", None, now());
    assert_eq!(retry.resets_at, Some(UtcDateTime::parse("2026-01-01T00:01:30Z").unwrap()));

    assert_eq!(classify("quota exhausted", None, now()).resets_at, None);
  }

  #[test]
  fn a_bare_refusal_answer_sorts_but_a_structured_answer_does_not() {
    assert!(bare_answer_refusal("Reached free model rate limit. Resets in 1h").is_some());
    assert!(bare_answer_refusal("⚠️ your account has been banned").is_some());
    assert!(bare_answer_refusal("Failed to authenticate. API Error: 401").is_some());
    assert!(bare_answer_refusal("HTTP 429 Too Many Requests").is_some());
    assert!(bare_answer_refusal("rate limit reached, try again").is_some());
    // A numbered answer that mentions a quota is a real answer, not a refusal.
    let answer = "(1) The page covers quotas.\n(2) none\n(3) none\n(4) none\n(5) none\n(6) none\n(7) none\n(8) none";
    assert!(bare_answer_refusal(answer).is_none());
    assert!(bare_answer_refusal("").is_none());
    assert!(bare_answer_refusal("the answer is prose with no refusal").is_none());
  }

  #[test]
  fn a_quota_mention_without_error_context_is_content_not_a_refusal() {
    // The cold-read probe's discussion answers: verdict lines, numbered items, and bare limit nouns stay content.
    for answer in [
      "FAIL: 页面提到 Individual quota reached 和 quota 限制未作解释",
      "1. 无\n2. 提到 Resets in 54m34s 的说明不够清楚",
      "quota",
      "rate limit",
      "usage limit",
      "the page discusses rate limits and quotas",
    ] {
      assert!(bare_answer_refusal(answer).is_none(), "{answer:?}");
    }
    // The same nouns with error context or a stated reset still sort as refusals.
    for answer in [
      "quota exhausted for this account",
      "your quota has been exhausted. Resets in 30m",
      "rate limit exceeded",
    ] {
      assert!(bare_answer_refusal(answer).is_some(), "{answer:?}");
    }
  }

  #[test]
  fn retry_after_http_date_and_iso_timestamp_give_resets_at() {
    // An RFC 2822 HTTP-date and an RFC 3339 timestamp each name the instant the wait ends.
    let http_date = classify("HTTP 429\nRetry-After: Wed, 21 Oct 2026 07:28:00 GMT", None, now());
    assert_eq!(http_date.resets_at, Some(UtcDateTime::parse("2026-10-21T07:28:00Z").unwrap()));
    let iso = classify("HTTP 429\nRetry-After: 2026-12-20T00:00:00Z", None, now());
    assert_eq!(iso.resets_at, Some(UtcDateTime::parse("2026-12-20T00:00:00Z").unwrap()));

    // A timestamp that is not in the future states no reset, and a digit-led timestamp is no seconds count.
    assert_eq!(
      classify("HTTP 429\nRetry-After: Wed, 21 Oct 2020 07:28:00 GMT", None, now()).resets_at,
      None
    );
    let stated = stated_reset("Retry-After: 2026-12-20T00:00:00Z", now().into_inner()).unwrap();
    assert_eq!(stated.after, Duration::from_secs(353 * 86_400));
  }

  #[test]
  fn devin_reset_spellings_read_through_the_shared_parser() {
    // A clock with no date is its next occurrence, and the duration stays the wait.
    let text = "Your limit will reset in 9 hours 31 minutes (at 15:01 UTC).";
    for (now, reset) in [
      ("2026-01-01T05:29:53Z", "2026-01-01T15:01:00Z"),
      ("2026-01-01T15:02:00Z", "2026-01-02T15:01:00Z"),
    ] {
      let stated = stated_reset(text, UtcDateTime::parse(now).unwrap().into_inner()).unwrap();
      assert_eq!(stated.after, Duration::from_secs(9 * 3_600 + 31 * 60));
      assert_eq!(stated.resets_at, UtcDateTime::parse(reset).unwrap().into_inner(), "{now}");
    }

    // The clock names the instant the wait ends, in the year nearest to that end.
    let daily_now = UtcDateTime::parse("2026-11-07T08:19:00Z").unwrap().into_inner();
    let daily =
      stated_reset("Your limit will reset in 15 hours 42 minutes (at Nov 8 00:01 UTC).", daily_now)
        .unwrap();
    assert_eq!(daily.after, Duration::from_secs(15 * 3_600 + 42 * 60));
    assert_eq!(daily.resets_at, UtcDateTime::parse("2026-11-08T00:01:00Z").unwrap().into_inner());

    // A clock that is not a valid date gives no reset at all, as the Devin parser did before it moved here.
    assert_eq!(stated_reset("reset in 1 hour (at Feb 30 00:01 UTC)", daily_now), None);
    assert_eq!(resets_at("reset in 3 weeks", now()), None);
  }

  #[test]
  fn a_zero_second_reset_with_a_clock_states_the_clock_instant() {
    let text = "Your limit will reset in 0 seconds (at 02:09 UTC).";
    let at = |text: &str| UtcDateTime::parse(text).unwrap().into_inner();

    // Read before the clock, the wait is the time left until it.
    let stated = stated_reset(text, at("2026-12-23T02:08:34Z")).unwrap();
    assert_eq!(stated.after, Duration::from_secs(26));
    assert_eq!(stated.resets_at, at("2026-12-23T02:09:00Z"));

    // Read after the clock's minute, the same instant is named with no wait left.
    let stated = stated_reset(text, at("2026-12-23T02:09:30Z")).unwrap();
    assert_eq!(stated.after, Duration::ZERO);
    assert_eq!(stated.resets_at, at("2026-12-23T02:09:00Z"));

    // A zero duration with no clock states no reset.
    assert_eq!(stated_reset("reset in 0 seconds", now().into_inner()), None);
  }
}
