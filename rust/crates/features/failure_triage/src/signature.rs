//! The cause lines of one run: cleaning, the ordered cause patterns, normalization, the no-cause shapes and the
//! signature keys.
//!
//! A run's error material comes from five sources. The first is the error text of the newest `result` event in the
//! run's event log, when that event reports an error. Then come the `error` events of that log (newest first), the end
//! of its `agent.stderr.log`, the `terminal_reason` of its `result` event, and the `error` field of its run record. A
//! backend notice line, the `[<backend>:<kind>] {json}` shape, is no cause, so extraction drops it from every text.
//!
//! Extraction picks the first cause the ordered `PATTERNS` list in this file finds across the event texts. A hit names
//! its own line, the last such line for a class word, or the block from that line to the end of the text. A stream (the
//! stderr tail, or an `error` event of several lines) names a cause only through a hit, so the progress lines before an
//! error never become the reason. A one-line `error` field of the run record ranks ahead of the stderr tail's hit
//! (`record_cause`). A stream with no hit takes the `NoErrorLine` shape. A one-line error text names its own cause. A
//! record whose only material is notice lines, or that fits one of the closed no-cause shapes, has no cause to judge.

use std::sync::{LazyLock, OnceLock};

use charliebot_core::credentials::API_KEY_FIELD;
use regex::{Regex, RegexSet};

use crate::progress::without_progress_lines;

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
pub(crate) fn cause_material(text: &str) -> Option<String> {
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

/// The material a verbatim cause names: the cause material without CharlieBot's progress lines, which name no
/// failure. `ends` holds the progress lines of the run's stderr tail when the material is the run record's `error`.
/// `None` when the material is progress lines alone.
pub(crate) fn verbatim_material(material: &str, ends: &[String]) -> Option<String> {
  cause_material(&without_progress_lines(material, ends))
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

const PATTERNS: [CausePattern; 22] = [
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
    expression: r"(?i)(service may be temporarily overloaded|overloaded_error|(?:(?m:^)|[^\w\n-])50[23](?:[^\w-]|$))",
    shape: MatchShape::WholeText,
  },
  // A model route's policy refusal sits on the line that opens "Failed to authenticate". Its key is the refusal
  // sentence, so the refusal keys apart from a login failure.
  CausePattern {
    expression: r"(?i)request rejected in accordance with our terms of use and policies\.?",
    shape: MatchShape::Fragment,
  },
  CausePattern {
    expression: r"(?i)(Failed to authenticate|oauth_org_not_allowed|invalid x-api-key|(?:^|[^\w-])401(?:[^\w-]|$)|Unauthorized|authentication_error)",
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
  // The launch's round-end exit. It is a fragment, so the progress lines of the same launch do not hide it.
  CausePattern {
    expression: r"(?m)^improve launch: exited \d+ during .*",
    shape: MatchShape::Fragment,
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
pub(crate) fn anchor(text: &str) -> String {
  redact(text).chars().take(MAX_ANCHOR_CHARS).collect()
}

/// Whether the text holds only banner lines. The banner reaches a log or an event colored, so the escapes come off
/// before the lines are read.
pub(crate) fn banner_only(text: &str) -> bool {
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
/// of a status pattern, and a per-request value names no cause. A class-word pattern reads the text without its
/// progress lines, so no progress line names a failure; `ends` holds the progress lines of the run's stderr tail when
/// `text` is the run record's `error`, whose character cut can leave a progress line without its prefix. A fragment
/// pattern reads every line, since it names the failure itself.
pub(crate) fn match_cause(text: &str, ends: &[String]) -> Option<String> {
  let masked;
  let text = if contains_uuid_candidate(text) {
    masked = UUID.replace_all(text, "<uuid>").into_owned();
    masked.as_str()
  } else {
    text
  };
  let class_owned = without_progress_lines(text, ends);
  let class_text: &str = &class_owned;
  let folded = text.to_ascii_lowercase();
  let class_folded = class_text.to_ascii_lowercase();
  for (index, pattern) in PATTERNS.iter().enumerate() {
    let (haystack, haystack_folded) = match pattern.shape {
      MatchShape::Fragment => (text, folded.as_str()),
      MatchShape::WholeLine | MatchShape::WholeText => (class_text, class_folded.as_str()),
    };
    if !pattern_may_match(index, haystack, haystack_folded) {
      continue;
    }
    let expression = PATTERN_REGEXES[index].get_or_init(|| {
      Regex::new(pattern.expression).expect("the matching cause expression is valid")
    });
    let cause = match pattern.shape {
      // A class word names the last line that carries it: the failure is printed after the lines before it.
      MatchShape::WholeLine => haystack
        .lines()
        .rev()
        .find(|line| expression.is_match(line))
        .map(|line| line.trim().to_string()),
      MatchShape::WholeText => expression.find(haystack).map(|found| {
        let line_start = haystack[..found.start()].rfind('\n').map_or(0, |index| index + 1);
        haystack[line_start..].to_string()
      }),
      MatchShape::Fragment => expression.find(haystack).map(|found| found.as_str().to_string()),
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
    21 => text.contains("improve launch: exited "),
    _ => unreachable!("every cause pattern has a prefilter"),
  }
}

/// The cause of one run, from the error text its newest result event reports, its error-event contents in file order,
/// its stderr tail and its terminal reason. A pattern hit in the result text or error events names the cause, then
/// `record`, the cause of a one-line record error, ranks ahead of the stderr tail's hit. Without a hit, the result
/// text names the cause whatever its lines are, else a one-line newest error event does, then a terminal reason with an
/// HTTP status. A stream with no hit takes the `NoErrorLine` shape. Backend notices name no cause, so a record of only
/// notices takes a no-cause shape.
pub fn extract_run_cause(
  error_texts: &[&str],
  result_error: Option<&str>,
  stderr: &str,
  terminal_reason: Option<&str>,
  record: Option<&ExtractedCause>,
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
    if let Some(line) = match_cause(text, &[]) {
      return ExtractedCause::Cause { line, anchor: anchor(text) };
    }
  }
  if !stderr_material.is_empty()
    && let Some(line) = match_cause(&stderr_material, &[])
  {
    let cause = ExtractedCause::Cause { line, anchor: anchor(&stderr_material) };
    return record.cloned().unwrap_or(cause);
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
  if let Some(line) = result_material.as_deref().and_then(|text| verbatim_material(text, &[])) {
    return ExtractedCause::Cause { anchor: anchor(&line), line };
  }
  // A one-line error event is its own message.
  if let Some(line) = error_materials
    .last()
    .filter(|text| !text.contains('\n'))
    .and_then(|text| verbatim_material(text, &[]))
  {
    return ExtractedCause::Cause { anchor: anchor(&line), line };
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
#[path = "signature_tests.rs"]
mod tests;
