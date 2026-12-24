//! The `## Test Conditions` section of a task spec: the one parser that `charliebot delegate` and the server share.
//!
//! The section holds one line per test condition, each ending with its source, or the single line `- (none)`. A
//! source is a requester's verbatim words, a current practice in a file, or the author's own proposal. The parser
//! checks the form only; the command checks that a quote was said and that a file exists.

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
  /// The practice in use, named by an absolute path on this host or by `<branch>:<path>` on the repository's origin.
  Current(CurrentRef<'a>),
  /// The author's own proposal, which no check verifies.
  Own,
}

/// The file that holds a current practice.
#[derive(Debug, PartialEq, Eq)]
pub enum CurrentRef<'a> {
  Absolute(&'a str),
  Branch { branch: &'a str, path: &'a str },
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
  let Some((heading_line, lines)) = section_lines(spec) else {
    return Ok(None);
  };
  let mut conditions = Vec::new();
  let mut none_line = None;
  for (number, line) in lines {
    let line = line.trim();
    if line.is_empty() {
      continue;
    }
    if line == NONE_LINE {
      if let Some(first_line) = none_line {
        return Err(format!(
          "## {TEST_CONDITIONS_HEADING} line {number} repeats `{NONE_LINE}` from line {first_line}; write it once alone. Accepted forms: {ACCEPTED_FORMS}"
        ));
      }
      none_line = Some(number);
      continue;
    }
    let refuse = |reason: &str| {
      format!(
        "## {TEST_CONDITIONS_HEADING} line {number} {reason}: {line}. Accepted forms: {ACCEPTED_FORMS}"
      )
    };
    let Some(body) = line.strip_prefix("- ") else {
      return Err(refuse("is in none of the accepted forms"));
    };
    let Some((text, source)) = split_source(body) else {
      return Err(refuse("names no source"));
    };
    let text = text.trim();
    if text.is_empty() {
      return Err(refuse("names no condition"));
    }
    let source = parse_source(source).map_err(|reason| refuse(&reason))?;
    conditions.push(TestCondition { text, source, line: number });
  }
  if let Some(none_line) = none_line.filter(|_| !conditions.is_empty()) {
    return Err(format!(
      "## {TEST_CONDITIONS_HEADING} line {none_line} lists `{NONE_LINE}` beside a condition; write one or the other. Accepted forms: {ACCEPTED_FORMS}"
    ));
  }
  if none_line.is_none() && conditions.is_empty() {
    return Err(format!(
      "## {TEST_CONDITIONS_HEADING} line {heading_line} section lists no condition; write `{NONE_LINE}` when there is none. Accepted forms: {ACCEPTED_FORMS}"
    ));
  }
  Ok(Some(conditions))
}

/// Whether the spec's section lists at least one test condition.
pub fn lists_conditions(spec: &str) -> Result<bool, String> {
  Ok(parse(spec)?.is_some_and(|conditions| !conditions.is_empty()))
}

/// The heading's 1-based line number and the numbered lines of the section's body, from the line after its heading to
/// the next heading. `None` when the spec has no such heading.
fn section_lines(spec: &str) -> Option<(usize, Vec<(usize, &str)>)> {
  let mut lines = spec.lines().enumerate();
  let (heading, _) = lines.by_ref().find(|(_, line)| {
    line
      .strip_prefix("## ")
      .is_some_and(|name| name.trim_end_matches([' ', '\t']) == TEST_CONDITIONS_HEADING)
  })?;
  let body = lines
    .take_while(|(_, line)| !(line.starts_with("## ") && line.len() > 3))
    .map(|(index, line)| (index + 1, line))
    .collect();
  Some((heading + 1, body))
}

/// Splits a line body at the first ` | ` that a source form follows, so a condition may itself hold a ` | `.
fn split_source(body: &str) -> Option<(&str, &str)> {
  body.match_indices(" | ").find_map(|(index, _)| {
    let source = &body[index + 3..];
    let is_source =
      source == "own" || source.starts_with("requester: 「") || source.starts_with("current: ");
    is_source.then_some((&body[..index], source))
  })
}

fn parse_source(source: &str) -> Result<Source<'_>, String> {
  if source == "own" {
    return Ok(Source::Own);
  }
  if let Some(current) = source.strip_prefix("current: ") {
    return parse_current(current.trim()).map(Source::Current);
  }
  let Some(tail) = source.strip_prefix("requester: ") else {
    return Err("names no source in an accepted form".to_string());
  };
  let Some((quote, session_id, kind)) = parse_requester_quote(tail) else {
    return Err(
      "requester source must read 「<verbatim words>」 (session <id>, <kind>)".to_string(),
    );
  };
  if quote.is_empty() {
    return Err("requester quote is empty".to_string());
  }
  if session_id.len() != SESSION_ID_LEN {
    return Err(format!("requester session id must be {SESSION_ID_LEN} characters: {session_id}"));
  }
  let Some(kind) = RequesterKind::parse(kind) else {
    return Err(format!("requester kind must be user, agent, scheduled or thread: {kind}"));
  };
  Ok(Source::Requester { quote, session_id, kind })
}

fn parse_current(path: &str) -> Result<CurrentRef<'_>, String> {
  if path.starts_with('/') {
    return Ok(CurrentRef::Absolute(path));
  }
  match path.split_once(':') {
    Some((branch, path)) if !branch.is_empty() && !path.is_empty() => {
      Ok(CurrentRef::Branch { branch, path })
    }
    _ => Err("current source must be an absolute path or <branch>:<path>".to_string()),
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  const SESSION: &str = "11111111-2222-3333-4444-555555555555";

  fn spec(section: &str) -> String {
    format!("## Goal\n\nRun it.\n\n## Test Conditions\n\n{section}\n\n## Delivery\n\n- branch\n")
  }

  #[test]
  fn a_spec_without_the_section_parses_to_none() {
    assert_eq!(parse("## Goal\n\nRun it.\n").unwrap(), None);
  }

  #[test]
  fn none_alone_parses_to_no_conditions() {
    assert_eq!(parse(&spec("- (none)")).unwrap(), Some(Vec::new()));
  }

  #[test]
  fn a_second_none_line_is_refused_naming_its_line_and_the_forms() {
    let error = parse(&spec("- (none)\n- (none)")).unwrap_err();
    assert!(error.contains("line 8"), "{error}");
    assert!(error.contains("repeats `- (none)`"), "{error}");
    assert!(error.contains("Accepted forms"), "{error}");
  }

  #[test]
  fn each_source_form_parses_to_its_source() {
    let section = format!(
      "- timeout of 30 seconds | requester: 「页面超时为 30 秒」 (session {SESSION}, user)\n\
       - three runs per page | current: /srv/code/page_load_check.py\n\
       - pages without a title are left out | current: main:src/page_load_check.py\n\
       - median load time | own"
    );
    let text = spec(&section);
    let conditions = parse(&text).unwrap().unwrap();
    assert_eq!(conditions.len(), 4);
    assert_eq!(
      conditions[0].source,
      Source::Requester {
        quote: "页面超时为 30 秒",
        session_id: SESSION,
        kind: RequesterKind::User
      }
    );
    assert_eq!(
      conditions[1].source,
      Source::Current(CurrentRef::Absolute("/srv/code/page_load_check.py"))
    );
    assert_eq!(
      conditions[2].source,
      Source::Current(CurrentRef::Branch { branch: "main", path: "src/page_load_check.py" })
    );
    assert_eq!(conditions[3].source, Source::Own);
    assert_eq!(
      conditions.iter().map(|condition| condition.line).collect::<Vec<_>>(),
      [7, 8, 9, 10]
    );
  }

  #[test]
  fn a_condition_may_hold_a_bar_before_its_source() {
    let text = spec("- a | b | own");
    let conditions = parse(&text).unwrap().unwrap();
    assert_eq!(conditions[0].text, "a | b");
  }

  #[test]
  fn a_line_in_no_form_names_its_line_and_the_forms() {
    let error = parse(&spec("- timeout of 30 seconds")).unwrap_err();
    assert!(error.contains("line 7"), "{error}");
    assert!(error.contains("names no source"), "{error}");
    assert!(error.contains(NONE_LINE), "{error}");
  }

  #[test]
  fn a_prose_line_in_the_section_is_refused_naming_its_line() {
    let error = parse(&spec("The timeout is 30 seconds.")).unwrap_err();
    assert!(error.contains("line 7"), "{error}");
    assert!(error.contains("accepted forms"), "{error}");
  }

  #[test]
  fn none_beside_a_condition_is_refused_naming_its_line() {
    let error = parse(&spec("- (none)\n- timeout | own")).unwrap_err();
    assert!(error.contains("line 7"), "{error}");
    assert!(error.contains("beside a condition"), "{error}");
  }

  #[test]
  fn an_empty_section_is_refused_naming_the_heading_line_and_the_none_form() {
    let error = parse(&spec("")).unwrap_err();
    assert!(error.contains("line 5"), "{error}");
    assert!(error.contains(NONE_LINE), "{error}");
  }

  #[test]
  fn a_requester_session_id_of_the_wrong_length_is_refused() {
    let error =
      parse(&spec("- timeout | requester: 「页面超时」 (session short, user)")).unwrap_err();
    assert!(error.contains("line 7"), "{error}");
    assert!(error.contains("36 characters"), "{error}");
  }

  #[test]
  fn an_unknown_requester_kind_is_refused() {
    let error =
      parse(&spec(&format!("- timeout | requester: 「页面超时」 (session {SESSION}, friend)")))
        .unwrap_err();
    assert!(error.contains("line 7"), "{error}");
    assert!(error.contains("requester kind"), "{error}");
  }

  #[test]
  fn a_current_source_that_is_neither_a_path_nor_a_branch_ref_is_refused() {
    let error = parse(&spec("- timeout | current: just-a-name")).unwrap_err();
    assert!(error.contains("line 7"), "{error}");
    assert!(error.contains("current source"), "{error}");
  }

  #[test]
  fn the_section_ends_at_the_next_heading() {
    let text = spec("- timeout of 30 seconds | own");
    let parsed = parse(&text).unwrap().unwrap();
    assert_eq!(parsed.len(), 1);
  }
}
