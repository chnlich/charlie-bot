//! The `## Test Conditions` section of a task spec: the one parser that `charliebot delegate` and the server share.
//!
//! The section holds one line per test condition, each ending with its source, or the single line `- (none)`. A
//! source is a requester's verbatim words, a current practice in a file, or the author's own proposal. The parser
//! checks the form only; the command checks that a quote was said and that a file exists.

use crate::metadata::heading_line;
use crate::requester_quotes::{RequesterKind, parse_requester_quote};

/// The heading of the section.
pub const TEST_CONDITIONS_HEADING: &str = "Test Conditions";

/// [`NONE_LINE`] as a literal, for a `concat!`, which takes no const.
#[macro_export]
macro_rules! task_spec_none_line {
  () => {
    "- (none)"
  };
}

/// The line that an empty task spec section writes: `## Source Files`, `## Expected Outputs` and `## Test Conditions`.
pub const NONE_LINE: &str = task_spec_none_line!();

/// The accepted line forms, named by every refusal of the section.
pub const ACCEPTED_FORMS: &str = "- <condition> | requester: 「<verbatim words>」 (session <36-character session id>, <user|agent|scheduled|thread>); \
- <condition> | current: <absolute path, or <branch>:<path>>; - <condition> | own; or - (none) alone";

/// The length of a session id.
const SESSION_ID_LEN: usize = 36;

/// Where a test condition's value comes from.
#[derive(Debug, PartialEq, Eq)]
pub enum Source<'a> {
  /// The words that a requester said, which must appear in an event of `kind` in session `session_id`.
  Requester { quote: &'a str, session_id: &'a str, kind: RequesterKind },
  /// The practice in use, in the file at an absolute path on this host.
  CurrentFile(&'a str),
  /// The practice in use, in the file at `<branch>:<path>` on the repository's origin.
  CurrentBranch { branch: &'a str, path: &'a str },
  /// The author's own proposal, which no check verifies.
  Own,
}

/// One line of the section: the condition, its source, and the 1-based line it sits on in the spec file.
#[derive(Debug, PartialEq, Eq)]
pub struct TestCondition<'a> {
  pub text: &'a str,
  pub source: Source<'a>,
  pub line: usize,
}

/// The section's conditions: `None` when the spec has no `## Test Conditions` section, an empty list for `- (none)`,
/// and the listed conditions otherwise. A malformed line refuses the whole section, and the error names that line.
pub fn parse(spec: &str) -> Result<Option<Vec<TestCondition<'_>>>, String> {
  let Some(heading) = heading_line(spec, TEST_CONDITIONS_HEADING) else {
    return Ok(None);
  };
  let refuse = |line: usize, reason: String| {
    format!("## {TEST_CONDITIONS_HEADING} line {line} {reason}. Accepted forms: {ACCEPTED_FORMS}")
  };
  let mut conditions = Vec::new();
  let mut none_line = None;
  let body = (heading + 2..)
    .zip(spec.lines().skip(heading + 1))
    .take_while(|(_, line)| !(line.starts_with("## ") && line.len() > 3));
  for (number, line) in body {
    let line = line.trim();
    if line == NONE_LINE {
      if let Some(first_line) = none_line {
        let reason = format!("repeats `{NONE_LINE}` from line {first_line}; write it once alone");
        return Err(refuse(number, reason));
      }
      none_line = Some(number);
    } else if !line.is_empty() {
      let (text, source) =
        parse_line(line).map_err(|reason| refuse(number, format!("{reason}: {line}")))?;
      conditions.push(TestCondition { text, source, line: number });
    }
  }
  match none_line {
    Some(line) if !conditions.is_empty() => {
      Err(refuse(line, format!("lists `{NONE_LINE}` beside a condition; write one or the other")))
    }
    None if conditions.is_empty() => Err(refuse(
      heading + 1,
      format!("section lists no condition; write `{NONE_LINE}` when there is none"),
    )),
    _ => Ok(Some(conditions)),
  }
}

/// The condition and the source of one line, or the reason that the line is in none of the accepted forms. The source
/// starts at the first ` | ` that a source form follows, so a condition may itself hold a ` | `.
fn parse_line(line: &str) -> Result<(&str, Source<'_>), String> {
  let body = line.strip_prefix("- ").ok_or("is in none of the accepted forms")?;
  let (text, source) = body
    .match_indices(" | ")
    .map(|(index, bar)| (body[..index].trim(), &body[index + bar.len()..]))
    .find(|(_, source)| {
      *source == "own" || source.starts_with("requester: 「") || source.starts_with("current: ")
    })
    .ok_or("names no source")?;
  if text.is_empty() {
    return Err("names no condition".to_string());
  }
  let source = if let Some(tail) = source.strip_prefix("requester: ") {
    let (quote, session_id, kind) = parse_requester_quote(tail)
      .ok_or("requester source must read 「<verbatim words>」 (session <id>, <kind>)")?;
    if quote.is_empty() {
      return Err("requester quote is empty".to_string());
    }
    if session_id.len() != SESSION_ID_LEN {
      return Err(format!(
        "requester session id must be {SESSION_ID_LEN} characters: {session_id}"
      ));
    }
    let kind = RequesterKind::parse(kind)
      .ok_or_else(|| format!("requester kind must be user, agent, scheduled or thread: {kind}"))?;
    Source::Requester { quote, session_id, kind }
  } else if let Some(path) = source.strip_prefix("current: ") {
    let path = path.trim();
    match path.split_once(':') {
      _ if path.starts_with('/') => Source::CurrentFile(path),
      Some((branch, path)) if !branch.is_empty() && !path.is_empty() => {
        Source::CurrentBranch { branch, path }
      }
      _ => return Err("current source must be an absolute path or <branch>:<path>".to_string()),
    }
  } else {
    Source::Own
  };
  Ok((text, source))
}

#[cfg(test)]
mod tests {
  use super::*;

  const SESSION: &str = "11111111-2222-3333-4444-555555555555";

  fn spec(section: &str) -> String {
    format!("## Goal\n\nRun it.\n\n## Test Conditions\n\n{section}\n\n## Delivery\n\n- branch\n")
  }

  #[test]
  fn each_accepted_form_parses_to_its_condition_source_and_line() {
    assert_eq!(parse("## Goal\n\nRun it.\n"), Ok(None));
    assert_eq!(parse(&spec("- (none)")), Ok(Some(Vec::new())));
    let quoted = format!("- timeout | requester: 「页面超时为 30 秒」 (session {SESSION}, user)");
    let requester = Source::Requester {
      quote: "页面超时为 30 秒",
      session_id: SESSION,
      kind: RequesterKind::User,
    };
    let branch = Source::CurrentBranch { branch: "main", path: "src/check.py" };
    let section = format!(
      "{quoted}\n- three runs | current: /srv/check.py\n- a | b | current: main:src/check.py\n- median | own"
    );
    let expected = [
      ("timeout", requester),
      ("three runs", Source::CurrentFile("/srv/check.py")),
      ("a | b", branch),
      ("median", Source::Own),
    ];
    let expected = expected
      .into_iter()
      .zip(7..)
      .map(|((text, source), line)| TestCondition { text, source, line })
      .collect();
    assert_eq!(parse(&spec(&section)), Ok(Some(expected)));
  }

  #[test]
  fn each_malformed_section_is_refused_with_its_line_and_the_accepted_forms() {
    let friend = format!("- timeout | requester: 「x」 (session {SESSION}, friend)");
    let no_quote = format!("- timeout | requester: 「」 (session {SESSION}, user)");
    for (section, line, reason) in [
      ("- (none)\n- (none)", 8, "repeats `- (none)` from line 7"),
      ("- (none)\n- timeout | own", 7, "lists `- (none)` beside a condition"),
      ("", 5, "section lists no condition; write `- (none)`"),
      ("The timeout is 30 seconds.", 7, "is in none of the accepted forms"),
      ("- timeout of 30 seconds", 7, "names no source"),
      ("-  | own", 7, "names no condition"),
      ("- timeout | requester: 「x」 as said", 7, "requester source must read"),
      (no_quote.as_str(), 7, "requester quote is empty"),
      ("- timeout | requester: 「x」 (session short, user)", 7, "requester session id must be 36"),
      (friend.as_str(), 7, "requester kind must be"),
      ("- timeout | current: just-a-name", 7, "current source must be"),
    ] {
      let error = parse(&spec(section)).unwrap_err();
      assert!(error.starts_with(&format!("## Test Conditions line {line} {reason}")), "{error}");
      assert!(error.ends_with(ACCEPTED_FORMS), "{error}");
    }
  }
}
