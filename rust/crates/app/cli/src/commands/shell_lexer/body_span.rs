//! Whether the reader is sure that bash ends a heredoc body where the reader does. A guard that leaves a body out of its
//! rules relies on this: a body that bash ends earlier holds commands that run.

use std::ops::Range;

/// Whether a delimiter is written as one word of letters, digits and `_`, bare, quoted or escaped as a whole.
pub(super) fn is_plain_delimiter(delimiter: &str, written: &str) -> bool {
  delimiter.chars().all(|character| character == '_' || character.is_ascii_alphanumeric())
    && [
      delimiter.to_string(),
      format!("'{delimiter}'"),
      format!("\"{delimiter}\""),
      format!("\\{delimiter}"),
    ]
    .iter()
    .any(|form| form == written)
}

/// `span`, the body up to its delimiter line, when bash cannot end the body elsewhere. Inside a substitution bash can
/// also end a body at a line such as `EOF)`. An unquoted body joins a line that ends in `\` with the next, so its
/// delimiter line can differ from the reader's.
pub(super) fn sure_span(
  span: Range<usize>,
  delimiter: &str,
  expands: bool,
  body: &str,
) -> Option<Range<usize>> {
  let other_end = body
    .lines()
    .any(|line| line.strip_prefix(delimiter).is_some_and(|rest| rest.starts_with([')', '`'])));
  (!other_end && !(expands && body.contains("\\\n"))).then_some(span)
}
