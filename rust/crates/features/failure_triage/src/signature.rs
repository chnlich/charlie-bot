//! The cause lines of one run: cleaning, the ordered cause patterns, normalization, the no-cause shapes and the
//! signature keys.
//!
//! A run's error material comes from four sources, tried in this order. The first is the error text of the newest
//! `result` event in the run's event log, when that event reports an error. Then come the `error` events of that log
//! (newest first), the end of its `agent.stderr.log`, and last the `terminal_reason` of its `result` event. A backend
//! notice line, the `[<backend>:<kind>] {json}` shape, is no cause, so extraction drops it from every text.
//!
//! Extraction picks the first cause the ordered `PATTERNS` list in this file finds across those texts. A hit names its
//! own line, the last such line for a class word, or the block from that line to the end of the text. A stream (the
//! stderr tail, or an `error` event of several lines) names a cause only through a hit, so the progress lines before an
//! error never become the reason; a stream with no hit takes the `NoErrorLine` shape. A one-line error text names its
//! own cause. A record whose only material is notice lines, or that fits one of the closed no-cause shapes, has no
//! cause to judge.

use std::sync::{LazyLock, OnceLock};

use charliebot_core::credentials::API_KEY_FIELD;
use regex::{Regex, RegexSet};

/// The longest normalized cause line a signature carries, in characters.
pub const MAX_CAUSE_CHARS: usize = 240;

/// The longest example error text a row carries, in characters.
pub const MAX_ANCHOR_CHARS: usize = 200;

static ANSI: LazyLock<Regex> =
  LazyLock::new(|| Regex::new(r"\x1b\[[0-9;]*m").expect("the ANSI escape expression is valid"));

/// Lines that carry no cause: the LiteLLM banner, a log-retention note and an entry-path note.
static NOISE: LazyLock<RegexSet> = LazyLock::new(|| {
  RegexSet::new([
    r"^Provider List: https://docs\.litellm\.ai",
    r"^Give Feedback / Get Help:",
    r"^LiteLLM\.Info: If you need to debug this error",
    r"(?i)^[\w.:/-]*docs/providers$",
    r"^Command logs retained at:",
    r"^loading path=",
  ])
  .expect("every noise expression is valid")
});

/// A LiteLLM banner line, in its three-line form plus a provider-list URL whose line was cut short. A record made only
/// of these has no cause to read.
static BANNER: LazyLock<RegexSet> = LazyLock::new(|| {
  RegexSet::new([
    r"^Provider List: https://docs\.litellm\.ai",
    r"^Give Feedback / Get Help:",
    r"^LiteLLM\.Info: If you need to debug this error",
    r"(?i)^[\w.:/-]*docs/providers$",
    r"litellm\._turn_on_debug",
  ])
  .expect("every banner expression is valid")
});

/// A backend notice line: the `[<backend>:<kind>] {json}` shape a backend writes when it reports its own state. The
/// notice names no cause of the failure.
static BACKEND_NOTICE: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"^\[[A-Za-z0-9_.-]+:[A-Za-z0-9_.-]+\] \{.*\}$")
    .expect("the backend-notice expression is valid")
});

static UUID: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b")
    .expect("the uuid expression is valid")
});
static SESSION_PATH: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(&format!(r"{}/<uuid>", charliebot_core::config::SESSIONS_DIR_NAME))
    .expect("the session-path expression is valid")
});
static HEX: LazyLock<Regex> =
  LazyLock::new(|| Regex::new(r"\b[0-9a-f]{7,40}\b").expect("the hex expression is valid"));
/// A session id field value, and the OpenCode `ses_` id form: per-session identifiers belong to no signature.
static SESSION_FIELD: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
  [
    (r"(?i)(^|\s)session_id=[^\s]+", "${1}session_id=<session>"),
    (r"(?i)(^|\s)session=[^\s]+", "${1}session=<session>"),
    (r"\bses_[A-Za-z0-9]+\b", "<session>"),
  ]
  .into_iter()
  .map(|(pattern, replacement)| {
    (Regex::new(pattern).expect("every session-id expression is valid"), replacement)
  })
  .collect()
});
static PATH: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r#"/home/[^\s:'"]+|/tmp/[^\s:'"]+|/Users/[^\s:'"]+"#)
    .expect("the path expression is valid")
});
static TIMESTAMP: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"\b\d{4}-\d{2}-\d{2}T[\d:.]+Z?\b").expect("the timestamp expression is valid")
});
static NUMBER_WITH_UNIT: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"\b\d+(\.\d+)?\s?(ms|s|MB|GB|KiB|MiB|B)\b")
    .expect("the number-with-unit expression is valid")
});
static NUMBER: LazyLock<Regex> =
  LazyLock::new(|| Regex::new(r"\b\d+\b").expect("the number expression is valid"));

static API_KEY_REDACTION: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"(?i)(api_key[=:]\s*)[A-Za-z0-9_\-]{8,}").expect("the API-key expression is valid")
});
static BEARER_REDACTION: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"(?i)(bearer\s+)[A-Za-z0-9._\-]{8,}").expect("the bearer expression is valid")
});
static SK_REDACTION: LazyLock<Regex> =
  LazyLock::new(|| Regex::new(r"\bsk-[A-Za-z0-9_\-]{8,}").expect("the sk-key expression is valid"));
static TOKEN_REDACTION: LazyLock<Regex> =
  LazyLock::new(|| Regex::new(r"(?i)(token[=:]\s*)\S{8,}").expect("the token expression is valid"));
static SECRET_HEX: LazyLock<Regex> =
  LazyLock::new(|| Regex::new(r"\b[0-9a-f]{32,}\b").expect("the secret-hex expression is valid"));

static HTTP_STATUS: LazyLock<Regex> =
  LazyLock::new(|| Regex::new(r"\b[45]\d\d\b").expect("the http-status expression is valid"));

/// A log line's level. Only an ERROR line names a cause when the text carries levels at all.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LogLevel {
  Error,
  Other,
}

static LEVEL_FIELD: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"(?i)\blevel=(trace|debug|info|warn|warning|error)\b")
    .expect("the log-level field expression is valid")
});

/// The level of one log line, or `None` when the line carries none.
fn line_level(line: &str) -> Option<LogLevel> {
  if (!line.is_ascii() || line.to_ascii_lowercase().contains("level="))
    && let Some(captures) = LEVEL_FIELD.captures(line)
  {
    let level = captures.get(1).expect("the level is captured").as_str();
    return Some(if level.eq_ignore_ascii_case("error") {
      LogLevel::Error
    } else {
      LogLevel::Other
    });
  }
  let level = line
    .split_whitespace()
    .find(|level| matches!(*level, "TRACE" | "DEBUG" | "INFO" | "WARN" | "WARNING" | "ERROR"))?;
  Some(if level == "ERROR" { LogLevel::Error } else { LogLevel::Other })
}

/// Whether a line is a backend notice.
fn is_backend_notice(line: &str) -> bool {
  let line = line.trim();
  line.starts_with('[') && BACKEND_NOTICE.is_match(line)
}

/// The cause material of one error text: its lines without backend notices, and of those the ERROR-level lines when any
/// line carries a log level. A log dump with no ERROR line has no cause material, so extraction continues to an older
/// error event. Text made only of notice lines has none either.
fn cause_material(text: &str) -> Option<String> {
  let lines: Vec<&str> = text.lines().filter(|line| !is_backend_notice(line)).collect();
  if lines.is_empty() {
    return None;
  }
  let mut leveled = false;
  let mut errors = Vec::new();
  let copied_lines = lines.iter().copied();
  for line in copied_lines {
    match line_level(line) {
      Some(LogLevel::Error) => {
        leveled = true;
        errors.push(line);
      }
      Some(LogLevel::Other) => leveled = true,
      None => {}
    }
  }
  if !leveled {
    return Some(lines.join("\n"));
  }
  if errors.is_empty() { None } else { Some(errors.join("\n")) }
}

/// What part of the cause material a pattern's hit names. The shape follows what the hit alone says about the failure:
///
/// - [`MatchShape::Fragment`] when the matched text names the failure: a module name, a cron task file, a scope unit,
///   or the memory-cap text. The key is the fragment.
/// - [`MatchShape::WholeLine`] when the hit is a class word that many failures share, such as `timed out`, `killed` or
///   `401`. The key is the normalized last line that holds the hit, so two messages of one class keep two keys.
/// - [`MatchShape::WholeText`] for the Python inventory classes whose matched fragment is too narrow to identify the
///   failure. The key is the block from the line of the first hit to the end of the cleaned text.
#[derive(Clone, Copy)]
enum MatchShape {
  /// The matched fragment.
  Fragment,
  /// The block from the line of the hit to the end of the text.
  WholeText,
  /// The line holding the hit.
  WholeLine,
}

/// One ordered cause pattern: its expression and the part of the cause material a hit names.
#[derive(Clone, Copy)]
struct CausePattern {
  expression: &'static str,
  shape: MatchShape,
}

const PATTERNS: [CausePattern; 21] = [
  CausePattern {
    expression: r"the previous round still runs: unit \S+sc?ope exists",
    shape: MatchShape::Fragment,
  },
  CausePattern {
    expression: r"no cron task file under .* names session_id",
    shape: MatchShape::Fragment,
  },
  CausePattern { expression: r"No module named '([^']+)'", shape: MatchShape::Fragment },
  CausePattern {
    expression: r"failed to load skill \S+: missing YAML frontmatter",
    shape: MatchShape::Fragment,
  },
  CausePattern { expression: "session memory limit reached", shape: MatchShape::Fragment },
  CausePattern { expression: r"RateLimitError:.*", shape: MatchShape::WholeText },
  CausePattern {
    expression: r"(?i)(service may be temporarily overloaded|overloaded_error|502|503)",
    shape: MatchShape::WholeText,
  },
  // A model route's policy refusal sits on the line that opens "Failed to authenticate". Its key is the refusal
  // sentence, so the refusal keys apart from a login failure.
  CausePattern {
    expression: r"(?i)request rejected in accordance with our terms of use and policies\.?",
    shape: MatchShape::Fragment,
  },
  CausePattern {
    expression: r"(?i)(Failed to authenticate|oauth_org_not_allowed|invalid x-api-key|401|Unauthorized|authentication_error)",
    shape: MatchShape::WholeLine,
  },
  CausePattern {
    expression: r"(?i)(timed out|timeout after|TimeoutError|ETIMEDOUT|deadline exceeded)",
    shape: MatchShape::WholeLine,
  },
  CausePattern {
    expression: r"(?i)(out of memory|\bOOM\b|\bkilled\b|SIGKILL|SIGTERM)|(?m:^Terminated$)",
    shape: MatchShape::WholeLine,
  },
  CausePattern { expression: r"Traceback \(most recent call last\)", shape: MatchShape::WholeText },
  CausePattern { expression: r"(?m)^error(\[E\d+\])?:.*", shape: MatchShape::WholeText },
  CausePattern {
    expression: r"(?i)(worktree|already exists|not a git repository)",
    shape: MatchShape::WholeText,
  },
  CausePattern {
    expression: r"(?i)(assertion failed|AssertionError|assert_eq)",
    shape: MatchShape::WholeText,
  },
  CausePattern {
    expression: r"(?i)(Permission denied|EACCES|landlock|read-only file system)",
    shape: MatchShape::WholeText,
  },
  CausePattern {
    expression: r"(?i)(fatal: |CONFLICT \(|rejected|non-fast-forward)",
    shape: MatchShape::WholeText,
  },
  CausePattern {
    expression: r"(?i)(API Error|api_error|invalid_request_error)",
    shape: MatchShape::WholeText,
  },
  // The ssh client's own words for a dropped transport. The line names the interruption.
  CausePattern {
    expression: concat!(
      r"client_loop: send disconnect: .*|packet_write_wait: Connection to .*|Read from remote host .*",
      r"|Connection (?:reset|closed) by \S+ port \d+|Connection to \S+ closed by remote host",
    ),
    shape: MatchShape::WholeLine,
  },
  // A `Name: message` exception line, such as `ValueError: ...` or `litellm.BadRequestError: ...`.
  CausePattern { expression: r"(?m)^[\w.]*(Error|Exception): ", shape: MatchShape::WholeLine },
  // A status word as a standalone word. A word joined to others by `-` or `_` names an identifier, such as the
  // `failure` of a crate name, and no failure.
  CausePattern {
    expression: r"(?i)(^|[^\w-])(error|failed|failure|exception|panicked)([^\w-]|$)",
    shape: MatchShape::WholeLine,
  },
];

static PATTERN_REGEXES: LazyLock<Vec<OnceLock<Regex>>> =
  LazyLock::new(|| (0..PATTERNS.len()).map(|_| OnceLock::new()).collect());

/// The closed shapes of a record whose cause is not in the record.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NoCauseShape {
  /// The error text is blank after cleaning.
  EmptyText,
  /// The error text is the LiteLLM banner alone.
  BannerOnly,
  /// The record holds a `terminal_reason` with no HTTP status.
  TerminalReason,
  /// The record holds an exit code and no error text.
  ExitCodeOnly,
  /// The record's only cause text is a backend notice, which names no cause.
  BackendNotice,
  /// The record's output is a stream with no error line: progress lines, or a signal that names no failure.
  NoErrorLine,
}

impl NoCauseShape {
  /// The reason a row states for this shape.
  pub fn reason(self) -> &'static str {
    match self {
      NoCauseShape::EmptyText => "the record's error text is blank after cleaning",
      NoCauseShape::BannerOnly => "the record holds only the LiteLLM banner",
      NoCauseShape::TerminalReason => "the record holds only a terminal_reason with no HTTP status",
      NoCauseShape::ExitCodeOnly => "the record holds only the exit code",
      NoCauseShape::BackendNotice => {
        "the record's only cause text is a backend notice, which names no cause"
      }
      NoCauseShape::NoErrorLine => "the record's output holds no error line",
    }
  }
}

/// What extraction read from one run's error material.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ExtractedCause {
  /// A cause line to judge, with the redacted example text it came from.
  Cause { line: String, anchor: String },
  /// No cause to judge, with the shape that says why.
  NoCause { shape: NoCauseShape, anchor: String },
}

/// The text without ANSI escapes, blank lines and the noise lines that carry no cause.
pub fn clean(text: &str) -> String {
  let plain = if text.contains('\u{1b}') {
    ANSI.replace_all(text, "").into_owned()
  } else {
    text.to_string()
  };
  plain
    .lines()
    .filter(|line| !line.trim().is_empty() && !is_noise(line))
    .collect::<Vec<_>>()
    .join("\n")
}

fn is_noise(line: &str) -> bool {
  let folded = line.to_ascii_lowercase();
  if line.is_ascii()
    && !(line.starts_with("Provider List:")
      || line.starts_with("Give Feedback / Get Help:")
      || line.starts_with("LiteLLM.Info:")
      || folded.ends_with("docs/providers")
      || line.starts_with("Command logs retained at:")
      || line.starts_with("loading path="))
  {
    return false;
  }
  NOISE.is_match(line)
}

/// The text with credentials and long identifiers removed, before it reaches a row or a model.
pub fn redact(text: &str) -> String {
  let mut text = text.to_string();
  let folded = text.to_ascii_lowercase();
  if !text.is_ascii() || folded.contains(API_KEY_FIELD) {
    text = API_KEY_REDACTION.replace_all(&text, "$1<redacted>").into_owned();
  }
  if !text.is_ascii() || folded.contains("bearer") {
    text = BEARER_REDACTION.replace_all(&text, "$1<redacted>").into_owned();
  }
  if text.contains("sk-") {
    text = SK_REDACTION.replace_all(&text, "<redacted>").into_owned();
  }
  if !text.is_ascii() || folded.contains("token") {
    text = TOKEN_REDACTION.replace_all(&text, "$1<redacted>").into_owned();
  }
  if contains_ascii_hex_run(&text, 32) {
    text = SECRET_HEX.replace_all(&text, "<redacted>").into_owned();
  }
  text
}

/// The stable signature text of a cause line: identifiers, numbers, timestamps and per-session path segments
/// replaced, whitespace collapsed, and the first [`MAX_CAUSE_CHARS`] characters kept.
pub fn normalize(text: &str) -> String {
  let mut text = text.to_string();
  if contains_uuid_candidate(&text) {
    text = UUID.replace_all(&text, "<uuid>").into_owned();
  }
  if text.contains(charliebot_core::config::SESSIONS_DIR_NAME) && text.contains("<uuid>") {
    text = SESSION_PATH.replace_all(&text, "<session>").into_owned();
  }
  text = redact(&text);
  if text.contains('\u{1b}') {
    text = ANSI.replace_all(&text, "").into_owned();
  }
  let folded = text.to_ascii_lowercase();
  if !text.is_ascii()
    || folded.contains("session_id=")
    || folded.contains("session=")
    || text.contains("ses_")
  {
    for (expression, replacement) in SESSION_FIELD.iter() {
      text = expression.replace_all(&text, *replacement).into_owned();
    }
  }
  if contains_ascii_hex_run(&text, 7) {
    text = HEX.replace_all(&text, "<hex>").into_owned();
  }
  if text.contains("/home/") || text.contains("/tmp/") || text.contains("/Users/") {
    text = PATH.replace_all(&text, "<path>").into_owned();
  }
  if text.contains('T') && text.contains('-') && text.chars().any(char::is_numeric) {
    text = TIMESTAMP.replace_all(&text, "<ts>").into_owned();
  }
  if has_number_with_unit(&text) {
    text = NUMBER_WITH_UNIT.replace_all(&text, "<n>$2").into_owned();
  }
  if text.chars().any(char::is_numeric) {
    text = NUMBER.replace_all(&text, "<n>").into_owned();
  }
  text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(MAX_CAUSE_CHARS).collect()
}

fn contains_ascii_hex_run(text: &str, minimum: usize) -> bool {
  let mut run = 0;
  for byte in text.bytes() {
    if byte.is_ascii_hexdigit() {
      run += 1;
      if run >= minimum {
        return true;
      }
    } else {
      run = 0;
    }
  }
  false
}

fn contains_uuid_candidate(text: &str) -> bool {
  text.as_bytes().windows(36).any(|candidate| {
    candidate[8] == b'-'
      && candidate[13] == b'-'
      && candidate[18] == b'-'
      && candidate[23] == b'-'
      && candidate
        .iter()
        .enumerate()
        .all(|(index, byte)| matches!(index, 8 | 13 | 18 | 23) || byte.is_ascii_hexdigit())
  })
}

fn has_number_with_unit(text: &str) -> bool {
  if !text.is_ascii() {
    return text.chars().any(char::is_numeric);
  }
  let bytes = text.as_bytes();
  let units: [&[u8]; 7] = [b"ms", b"s", b"MB", b"GB", b"KiB", b"MiB", b"B"];
  let mut start = 0;
  while start < bytes.len() {
    if !bytes[start].is_ascii_digit() {
      start += 1;
      continue;
    }
    let mut end = start;
    while end < bytes.len() && bytes[end].is_ascii_digit() {
      end += 1;
    }
    if end < bytes.len() && bytes[end] == b'.' {
      let fraction_start = end + 1;
      end = fraction_start;
      while end < bytes.len() && bytes[end].is_ascii_digit() {
        end += 1;
      }
      if end == fraction_start {
        start += 1;
        continue;
      }
    }
    if end < bytes.len() && bytes[end].is_ascii_whitespace() {
      end += 1;
    }
    for unit in units {
      let unit_end = end + unit.len();
      if bytes.get(end..unit_end) == Some(unit)
        && bytes.get(unit_end).is_none_or(|byte| !byte.is_ascii_alphanumeric() && *byte != b'_')
      {
        return true;
      }
    }
    start = end.max(start + 1);
  }
  false
}

/// The redacted example text a row keeps for a cause or a no-cause shape.
fn anchor(text: &str) -> String {
  redact(text).chars().take(MAX_ANCHOR_CHARS).collect()
}

/// Whether the text holds only banner lines. The banner reaches a log or an event colored, so the escapes come off
/// before the lines are read.
fn banner_only(text: &str) -> bool {
  let plain = if text.contains('\u{1b}') {
    ANSI.replace_all(text, "").into_owned()
  } else {
    text.to_string()
  };
  let mut saw_banner = false;
  for line in plain.lines() {
    if line.trim().is_empty() {
      continue;
    }
    let folded = line.to_ascii_lowercase();
    if line.is_ascii()
      && !(line.starts_with("Provider List:")
        || line.starts_with("Give Feedback / Get Help:")
        || line.starts_with("LiteLLM.Info:")
        || folded.ends_with("docs/providers")
        || line.contains("litellm._turn_on_debug"))
    {
      return false;
    }
    if BANNER.is_match(line) {
      saw_banner = true;
      continue;
    }
    return false;
  }
  saw_banner
}

/// Whether an HTTP status appears in the text.
fn has_http_status(text: &str) -> bool {
  (text.contains('4') || text.contains('5')) && HTTP_STATUS.is_match(text)
}

/// The first cause the ordered pattern list finds in `text`. Request ids are masked first: a hex id can hold the digits
/// of a status pattern, and a per-request value names no cause.
fn match_cause(text: &str) -> Option<String> {
  let masked;
  let text = if contains_uuid_candidate(text) {
    masked = UUID.replace_all(text, "<uuid>").into_owned();
    masked.as_str()
  } else {
    text
  };
  let folded = text.to_ascii_lowercase();
  let indexed_patterns = PATTERNS.iter().enumerate();
  for (index, pattern) in indexed_patterns {
    if !pattern_may_match(index, text, &folded) {
      continue;
    }
    let expression = PATTERN_REGEXES[index].get_or_init(|| {
      Regex::new(pattern.expression).expect("the matching cause expression is valid")
    });
    let cause = match pattern.shape {
      // A class word names the last line that carries it: the failure is printed after the lines before it.
      MatchShape::WholeLine => text
        .lines()
        .rev()
        .find(|line| expression.is_match(line))
        .map(|line| line.trim().to_string()),
      MatchShape::WholeText => expression.find(text).map(|found| {
        let line_start = text[..found.start()].rfind('\n').map_or(0, |index| index + 1);
        text[line_start..].to_string()
      }),
      MatchShape::Fragment => expression.find(text).map(|found| found.as_str().to_string()),
    };
    if cause.is_some() {
      return cause;
    }
  }
  None
}

/// Whether a pattern's literal fragments occur before its full expression is compiled and checked.
fn pattern_may_match(index: usize, text: &str, folded: &str) -> bool {
  if !text.is_ascii() {
    return true;
  }
  let contains_any = |needles: &[&str]| needles.iter().any(|needle| folded.contains(needle));
  match index {
    0 => text.contains("the previous round still runs: unit ") && text.contains(" exists"),
    1 => text.contains("no cron task file under ") && text.contains(" names session_id"),
    2 => text.contains("No module named '"),
    3 => text.contains("failed to load skill ") && text.contains(": missing YAML frontmatter"),
    4 => text.contains("session memory limit reached"),
    5 => text.contains("RateLimitError:"),
    6 => contains_any(&["service may be temporarily overloaded", "overloaded_error", "502", "503"]),
    7 => contains_any(&["terms of use and policies"]),
    8 => contains_any(&[
      "failed to authenticate",
      "oauth_org_not_allowed",
      "invalid x-api-key",
      "401",
      "unauthorized",
      "authentication_error",
    ]),
    9 => contains_any(&[
      "timed out",
      "timeout after",
      "timeouterror",
      "etimedout",
      "deadline exceeded",
    ]),
    10 => contains_any(&["out of memory", "oom", "killed", "sigkill", "sigterm", "terminated"]),
    11 => text.contains("Traceback (most recent call last)"),
    12 => text.lines().any(|line| {
      line.starts_with("error:")
        || (line.starts_with("error[E")
          && line[7..].chars().take_while(char::is_ascii_digit).count() > 0)
    }),
    13 => contains_any(&["worktree", "already exists", "not a git repository"]),
    14 => contains_any(&["assertion failed", "assertionerror", "assert_eq"]),
    15 => contains_any(&["permission denied", "eacces", "landlock", "read-only file system"]),
    16 => contains_any(&["fatal: ", "conflict (", "rejected", "non-fast-forward"]),
    17 => contains_any(&["api error", "api_error", "invalid_request_error"]),
    18 => contains_any(&[
      "client_loop: send disconnect",
      "packet_write_wait: connection to",
      "read from remote host",
      "connection reset by",
      "connection closed by",
      "closed by remote host",
    ]),
    19 => text.contains("Error: ") || text.contains("Exception: "),
    20 => contains_any(&["error", "failed", "failure", "exception", "panicked"]),
    _ => unreachable!("every cause pattern has a prefilter"),
  }
}

/// The cause of one run, from the error text its newest result event reports, its error-event contents in file order,
/// its stderr tail and its terminal reason. The result text is the first candidate, then the error events newest first,
/// then the stderr tail: the first pattern hit in them names the cause. Without a hit, the result text names the cause
/// whatever its lines are, else a one-line newest error event does, then a terminal reason that carries an HTTP status.
/// A stream with no hit takes the `NoErrorLine` shape. Backend notice lines name no cause: a record whose only material
/// is notices takes a no-cause shape.
pub fn extract_run_cause(
  error_texts: &[&str],
  result_error: Option<&str>,
  stderr: &str,
  terminal_reason: Option<&str>,
) -> ExtractedCause {
  let error_cleaned: Vec<String> =
    error_texts.iter().map(|text| clean(text)).filter(|text| !text.is_empty()).collect();
  let error_materials: Vec<String> =
    error_cleaned.iter().filter_map(|text| cause_material(text)).collect();
  let result_cleaned = result_error.map(clean).filter(|text| !text.is_empty());
  let result_material = result_cleaned.as_deref().and_then(cause_material);
  let stderr_clean = clean(stderr);
  let stderr_material = cause_material(&stderr_clean).unwrap_or_default();
  let cause_candidates = result_material.iter().chain(error_materials.iter().rev());
  for text in cause_candidates {
    if let Some(line) = match_cause(text) {
      return ExtractedCause::Cause { line, anchor: anchor(text) };
    }
  }
  if !stderr_material.is_empty()
    && let Some(line) = match_cause(&stderr_material)
  {
    return ExtractedCause::Cause { line, anchor: anchor(&stderr_material) };
  }
  let mut parts: Vec<&str> = error_texts.to_vec();
  parts.extend(result_error);
  parts.push(stderr);
  let combined = parts.join("\n");
  if banner_only(&combined) {
    return ExtractedCause::NoCause {
      shape: NoCauseShape::BannerOnly,
      anchor: anchor(combined.trim()),
    };
  }
  // The result's error text is a report of its own, so it names the cause whatever its lines are.
  if let Some(text) = result_material.as_ref() {
    return ExtractedCause::Cause { line: text.clone(), anchor: anchor(text) };
  }
  // A one-line error event is its own message.
  if let Some(text) = error_materials.last().filter(|text| !text.contains('\n')) {
    return ExtractedCause::Cause { line: text.clone(), anchor: anchor(text) };
  }
  if let Some(reason) = terminal_reason
    && has_http_status(reason)
  {
    let line = format!("terminal_reason={reason}");
    return ExtractedCause::Cause { line: line.clone(), anchor: anchor(&line) };
  }
  let notice = result_cleaned
    .iter()
    .chain(error_cleaned.iter().rev())
    .chain(std::iter::once(&stderr_clean))
    .flat_map(|text| text.lines())
    .map(str::trim)
    .find(|line| is_backend_notice(line));
  if let Some(notice) = notice {
    return ExtractedCause::NoCause { shape: NoCauseShape::BackendNotice, anchor: anchor(notice) };
  }
  if let Some(reason) = terminal_reason {
    let line = format!("terminal_reason={reason}");
    return ExtractedCause::NoCause { shape: NoCauseShape::TerminalReason, anchor: anchor(&line) };
  }
  // A stream of several lines, or stderr text, that holds no error line: its progress lines name no failure.
  let multi_line_error = error_materials.iter().rev().find(|text| text.contains('\n'));
  if !stderr_clean.is_empty() || multi_line_error.is_some() {
    let stream = multi_line_error.map_or(stderr_clean.as_str(), String::as_str);
    return ExtractedCause::NoCause { shape: NoCauseShape::NoErrorLine, anchor: anchor(stream) };
  }
  if !error_texts.is_empty() || result_error.is_some() || !stderr.is_empty() {
    return ExtractedCause::NoCause { shape: NoCauseShape::EmptyText, anchor: String::new() };
  }
  ExtractedCause::NoCause { shape: NoCauseShape::ExitCodeOnly, anchor: String::new() }
}

/// The cause a run record's own `error` field names. The field is the run's report of its failure, so its text names
/// the cause whatever its lines are, as a result event's error text does. A blank field, a field of backend notices
/// and a field of the LiteLLM banner name no cause, so they yield `None`.
pub fn record_error_cause(error: &str) -> Option<ExtractedCause> {
  let cleaned = clean(error);
  if banner_only(&cleaned) {
    return None;
  }
  let material = cause_material(&cleaned)?;
  let line = match_cause(&material).unwrap_or_else(|| material.clone());
  Some(ExtractedCause::Cause { line, anchor: anchor(&material) })
}

/// The exit-code text of a signature: the number, or `null` when the record finished without one.
pub fn exit_text(exit_code: Option<i32>) -> String {
  match exit_code {
    Some(code) => code.to_string(),
    None => "null".to_string(),
  }
}

/// The signature of a run record.
pub fn run_signature(
  kind: &str,
  exit_code: Option<i32>,
  backend: &str,
  cause: &ExtractedCause,
) -> String {
  let exit = exit_text(exit_code);
  match cause {
    ExtractedCause::Cause { line, .. } => format!("run:{kind}:{exit}:{}", normalize(line)),
    ExtractedCause::NoCause { .. } => format!("run:{kind}:{exit}:no-cause:{backend}"),
  }
}

/// The signature of one server-log error line.
pub fn log_signature(event: &str, message: &str) -> String {
  format!("log:{event}:{}", normalize(message))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn unicode_case_folding_keeps_redaction_and_cause_matching() {
    assert_eq!(redact("api_Key=abcdefgh toKen=abcdefgh"), "api_Key=<redacted> toKen=<redacted>");
    assert_eq!(normalize("ſession_id=private"), "session_id=<session>");
    assert_eq!(match_cause("trace\nKILLED by signal"), Some("KILLED by signal".to_string()));
    assert_eq!(clean("docſ/providers"), "");
  }

  fn cause(line: &str) -> ExtractedCause {
    ExtractedCause::Cause { line: line.to_string(), anchor: line.to_string() }
  }

  /// A backend notice in the shape the agent stderr log carries.
  const SYNTHETIC_NOTICE: &str =
    r#"[claude-code:unrecognized_model] {"model":"synthetic-model","query_source":"sdk"}"#;

  #[test]
  fn a_cause_line_beside_a_backend_notice_still_names_the_cause() {
    let text = format!("{SYNTHETIC_NOTICE}\nAssertionError: expected two");
    let extracted = extract_run_cause(&[], None, &text, None);
    assert_eq!(extracted, cause("AssertionError: expected two"));
  }

  #[test]
  fn the_two_improve_ux_exit_five_texts_share_one_signature_and_keep_a_cause() {
    let text = "improve runner: the previous round still runs: unit improve-ux.scope exists";
    let first = extract_run_cause(&[text], None, "", None);
    let second = extract_run_cause(&[text], None, "", None);
    assert_eq!(first, second);
    assert_eq!(
      run_signature("work", Some(5), "synthetic-backend", &first),
      "run:work:5:the previous round still runs: unit improve-ux.scope exists"
    );
    assert!(matches!(first, ExtractedCause::Cause { .. }));
  }

  #[test]
  fn a_log_dump_with_no_error_line_yields_to_the_older_error_line() {
    let info = "timestamp=2026-10-18T09:05:08.980Z level=INFO run=568bf1ce message=stream providerID=opencode \
                modelID=deepseek-v4.1-flash-free session.id=ses_eb1cc31f3ffez6qkkXU1c8k14m small=false";
    let failure = "OpenCode backend failed: OpenCode SSE stream carried no session progress";
    let cause = extract_run_cause(&[failure, info], None, "", None);
    assert_eq!(
      cause,
      ExtractedCause::Cause { line: failure.to_string(), anchor: failure.to_string() }
    );
    assert_eq!(
      run_signature("review", Some(-15), "synthetic-backend", &cause),
      format!("run:review:-15:{failure}")
    );
  }

  #[test]
  fn a_missing_yaml_frontmatter_skill_load_error_keeps_its_own_signature() {
    let cause = extract_run_cause(
      &[],
      None,
      "Reading additional input from stdin...\n\
       2026-10-19T06:09:24.154864Z ERROR codex_core::session::session: failed to load skill \
       /home/synthetic/.charliebot/skills/zhihu-colony-article/SKILL.md: missing YAML frontmatter delimited by ---",
      None,
    );
    assert_eq!(
      run_signature("work", Some(1), "synthetic-backend", &cause),
      "run:work:1:failed to load skill <path>: missing YAML frontmatter"
    );
  }

  #[test]
  fn the_no_cause_shapes_are_closed_and_distinct() {
    let empty = extract_run_cause(&["\u{1b}[0m   "], None, "", None);
    assert_eq!(
      empty,
      ExtractedCause::NoCause { shape: NoCauseShape::EmptyText, anchor: String::new() }
    );
    let whitespace = extract_run_cause(&["   \n\t"], None, "", None);
    assert_eq!(
      whitespace,
      ExtractedCause::NoCause { shape: NoCauseShape::EmptyText, anchor: String::new() }
    );
    let whitespace_stderr = extract_run_cause(&[], None, "  \n ", None);
    assert_eq!(
      whitespace_stderr,
      ExtractedCause::NoCause { shape: NoCauseShape::EmptyText, anchor: String::new() }
    );

    let banner =
      extract_run_cause(&["Provider List: https://docs.litellm.ai/docs/providers"], None, "", None);
    assert_eq!(
      banner,
      ExtractedCause::NoCause {
        shape: NoCauseShape::BannerOnly,
        anchor: "Provider List: https://docs.litellm.ai/docs/providers".to_string(),
      }
    );

    let terminal = extract_run_cause(&[], None, "", Some("api_error"));
    assert_eq!(
      terminal,
      ExtractedCause::NoCause {
        shape: NoCauseShape::TerminalReason,
        anchor: "terminal_reason=api_error".to_string()
      }
    );

    let exit = extract_run_cause(&[], None, "", None);
    assert_eq!(
      exit,
      ExtractedCause::NoCause { shape: NoCauseShape::ExitCodeOnly, anchor: String::new() }
    );

    let notice = extract_run_cause(&[SYNTHETIC_NOTICE], None, "", None);
    assert_eq!(
      notice,
      ExtractedCause::NoCause {
        shape: NoCauseShape::BackendNotice,
        anchor: SYNTHETIC_NOTICE.to_string()
      }
    );

    let progress = extract_run_cause(
      &[],
      None,
      "   Compiling charliebot-cli v0.1.0 (/home/synthetic/cli)\n    Finished `release` profile [optimized] target(s) in 1m",
      None,
    );

    for (cause, shape) in [
      (empty, NoCauseShape::EmptyText),
      (banner, NoCauseShape::BannerOnly),
      (terminal, NoCauseShape::TerminalReason),
      (exit, NoCauseShape::ExitCodeOnly),
      (notice, NoCauseShape::BackendNotice),
      (progress, NoCauseShape::NoErrorLine),
    ] {
      assert!(matches!(cause, ExtractedCause::NoCause { shape: found, .. } if found == shape));
      assert_eq!(
        run_signature("work", Some(1), "synthetic-backend", &cause),
        "run:work:1:no-cause:synthetic-backend"
      );
    }
  }

  #[test]
  fn a_record_error_that_is_only_a_banner_a_notice_or_blank_names_no_cause() {
    assert_eq!(record_error_cause("Provider List: https://docs.litellm.ai/docs/providers"), None);
    assert_eq!(record_error_cause(SYNTHETIC_NOTICE), None);
    assert_eq!(record_error_cause(" \n "), None);
    let cause = record_error_cause(
      "pool 'claude-haiku' has no selectable member:\n- claude-haiku: quota exhausted",
    );
    assert!(matches!(cause, Some(ExtractedCause::Cause { .. })), "{cause:?}");
  }

  #[test]
  fn the_colored_three_line_litellm_banner_is_no_cause() {
    let banner = "\u{1b}[1;31mProvider List: https://docs.litellm.ai/docs/providers\u{1b}[0m\n\
                  \u{1b}[1;31mGive Feedback / Get Help: https://github.com/BerriAI/litellm/issues/new\u{1b}[0m\n\
                  \u{1b}[1;31mLiteLLM.Info: If you need to debug this error, use `litellm._turn_on_debug()'.\u{1b}[0m";
    let cause = extract_run_cause(&[banner], None, "", None);
    assert_eq!(
      cause,
      ExtractedCause::NoCause { shape: NoCauseShape::BannerOnly, anchor: anchor(banner.trim()) }
    );
  }

  #[test]
  fn a_cut_short_banner_line_is_no_cause() {
    let text = "lm.ai/docs/providers\n\u{1b}[1;31mProvider List: https://docs.litellm.ai/docs/providers\u{1b}[0m";
    let cause = extract_run_cause(&[text], None, "", None);
    assert!(
      matches!(cause, ExtractedCause::NoCause { shape: NoCauseShape::BannerOnly, .. }),
      "{cause:?}"
    );
  }

  #[test]
  fn a_single_error_word_takes_its_whole_line() {
    let cause = extract_run_cause(
      &["starting\nError: No deferred tool marker found in the transcript\nrest"],
      None,
      "",
      None,
    );
    let ExtractedCause::Cause { line, .. } = cause else { panic!("{cause:?}") };
    assert_eq!(line, "Error: No deferred tool marker found in the transcript");
  }

  #[test]
  fn a_word_at_the_end_of_a_single_line_text_takes_that_line() {
    let extracted = extract_run_cause(&["the run failed"], None, "", None);
    let ExtractedCause::Cause { line, .. } = extracted else { panic!("{extracted:?}") };
    assert_eq!(line, "the run failed");
  }

  #[test]
  fn a_word_that_merely_contains_oom_is_not_an_oom_kill() {
    let extracted = extract_run_cause(&["the room is out of scope"], None, "", None);
    assert_eq!(extracted, cause("the room is out of scope"));
  }

  #[test]
  fn other_text_is_a_cause_and_a_terminal_reason_with_a_status_is_not_no_cause() {
    let other = extract_run_cause(&["something unexpected happened"], None, "", None);
    assert_eq!(other, cause("something unexpected happened"));
    let status = extract_run_cause(&[], None, "", Some("api_error status=503"));
    assert!(matches!(status, ExtractedCause::Cause { .. }));
  }

  #[test]
  fn a_request_id_that_holds_a_status_digit_run_names_no_cause() {
    let text = "upstream call failed for request 0a401b2c-3d4e-4f50-8a61-7b8c9d0e1f2a";
    let cause = extract_run_cause(&[text], None, "", None);
    assert_eq!(
      run_signature("work", Some(1), "synthetic-backend", &cause),
      "run:work:1:upstream call failed for request <uuid>"
    );
  }

  /// A synthetic result error in the shape a LiteLLM-routed backend reports. The request id is its only per-request
  /// value.
  fn payment_error(request_id: &str) -> String {
    format!(
      "API Error: 402 litellm.BadRequestError: OpenAIException - Insufficient Balance (request_id: {request_id})\n\n\
       LiteLLM: model group 'deepseek-flash' failed with the error above. No fallback was attempted."
    )
  }

  #[test]
  fn result_errors_that_differ_only_in_request_id_share_one_signature() {
    // The first id's hex digits hold `401`, which must not read as an auth failure.
    let first = payment_error("0a401b2c-3d4e-4f50-8a61-7b8c9d0e1f2a");
    let second = payment_error("9c7d6e5f-4a3b-4c2d-8e1f-0a9b8c7d6e5f");
    let first = run_signature(
      "work",
      Some(1),
      "synthetic-backend",
      &extract_run_cause(&[], Some(&first), "", None),
    );
    let second = run_signature(
      "work",
      Some(1),
      "synthetic-backend",
      &extract_run_cause(&[], Some(&second), "", None),
    );
    assert_eq!(first, second);
    assert_eq!(
      first,
      "run:work:1:API Error: <n> litellm.BadRequestError: OpenAIException - Insufficient Balance \
       (request_id: <uuid>) LiteLLM: model group 'deepseek-flash' failed with the error above. \
       No fallback was attempted."
    );
  }

  /// A result error whose class word is the auth pattern's `401`. The message after the status names the failure.
  const TAGS_CONFIGURATION_RESULT: &str = "Failed to authenticate. API Error: 401 Not allowed to access model due to \
    tags configuration. Passed model=deepseek-flash and tags=['deepseek']";

  #[test]
  fn an_auth_class_word_keys_the_line_that_names_the_failure() {
    let extracted = extract_run_cause(&[], Some(TAGS_CONFIGURATION_RESULT), "", None);
    assert_eq!(
      run_signature("manager_turn", Some(1), "synthetic-backend", &extracted),
      "run:manager_turn:1:Failed to authenticate. API Error: <n> Not allowed to access model due to tags \
       configuration. Passed model=deepseek-flash and tags=['deepseek']"
    );
  }

  #[test]
  fn a_vertex_policy_refusal_keys_on_its_sentence_not_on_the_login_line() {
    // A manager turn's result text, as the Vertex route's policy refusal carried it (2026-11-12).
    let refusal = r#"Failed to authenticate. API Error: 403 litellm.BadRequestError: Vertex_ai_betaException BadRequestError - b'{\n  "error": {\n    "code": 403,\n    "message": "Request rejected in accordance with our terms of use and policies.",\n    "status": "PERMISSION_DENIED"\n  }\n}\n'"#;
    let extracted = extract_run_cause(&[], Some(refusal), "", None);
    assert_eq!(
      run_signature("manager_turn", Some(1), "synthetic-backend", &extracted),
      "run:manager_turn:1:Request rejected in accordance with our terms of use and policies."
    );
  }

  /// The signature of one result error, for a run of the synthetic backend.
  fn result_signature(result: &str) -> String {
    run_signature(
      "work",
      Some(1),
      "synthetic-backend",
      &extract_run_cause(&[], Some(result), "", None),
    )
  }

  #[test]
  fn auth_failures_with_other_messages_get_other_signatures() {
    let expired =
      result_signature("Failed to authenticate. API Error: 401 OAuth token has expired");
    assert_eq!(
      expired,
      "run:work:1:Failed to authenticate. API Error: <n> OAuth token has expired"
    );
    assert_ne!(expired, result_signature(TAGS_CONFIGURATION_RESULT));
  }

  #[test]
  fn auth_failures_that_differ_only_in_request_id_share_one_signature() {
    let first = result_signature(
      "Failed to authenticate. API Error: 401 Not allowed (request_id: 0a401b2c-3d4e-4f50-8a61-7b8c9d0e1f2a)",
    );
    let second = result_signature(
      "Failed to authenticate. API Error: 401 Not allowed (request_id: 9c7d6e5f-4a3b-4c2d-8e1f-0a9b8c7d6e5f)",
    );
    assert_eq!(first, second);
  }

  #[test]
  fn timeouts_with_other_messages_get_other_signatures() {
    let gateway =
      extract_run_cause(&["Request timed out after 30 s waiting for the gateway"], None, "", None);
    let stream =
      extract_run_cause(&["Connection timed out while reading the model stream"], None, "", None);
    assert_ne!(
      run_signature("work", Some(1), "synthetic-backend", &gateway),
      run_signature("work", Some(1), "synthetic-backend", &stream)
    );
  }

  #[test]
  fn normalization_removes_ids_numbers_timestamps_and_paths() {
    let text = "run 023536a4-48d6-5183-b9f9-8b588ffa0e43 failed at 2026-11-01T20:19:51.151464Z after 12 s in \
                /home/synthetic/.charliebot/sessions/023536a4-48d6-5183-b9f9-8b588ffa0e43/data";
    assert_eq!(normalize(text), "run <uuid> failed at <ts> after <n>s in <path>");
    assert_eq!(normalize("sessions/023536a4-48d6-5183-b9f9-8b588ffa0e43/data"), "<session>/data");
  }

  #[test]
  fn secrets_do_not_reach_a_signature_or_an_anchor() {
    let text = "api_key=abcdefgh12345678 Authorization: Bearer abcdefgh12345 sk-abcdefgh12345";
    let redacted = redact(text);
    assert!(!redacted.contains("abcdefgh"));
    assert!(redacted.contains("<redacted>"));
  }
}
