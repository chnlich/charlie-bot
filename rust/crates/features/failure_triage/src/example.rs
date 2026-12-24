//! The example text a row keeps for the judge: redacted, then cut to [`MAX_ANCHOR_CHARS`] characters.
//!
//! A tool often prints its failure line (`fatal:`, `error:`) after a long preamble, so a plain head cut can drop the
//! only line that names the cause. When such a line ends past the cut, the example keeps that line and as much of the
//! text's start as still fits, and marks each omission with [`OMITTED`].

use crate::redact::redact;

/// The longest example error text a row carries, in characters.
pub(crate) const MAX_ANCHOR_CHARS: usize = 200;

/// Stands where characters were left out. It counts toward the limit.
const OMITTED: char = '…';

/// The prefixes of a line that names a failure.
const FAILURE_PREFIXES: [&str; 2] = ["fatal:", "error:"];

/// The redacted example text of `text`.
pub(crate) fn anchor(text: &str) -> String {
  let text = redact(text);
  match failure_line_past_cut(&text) {
    Some((start, end)) => keep_line(&text, start, end),
    None => text.chars().take(MAX_ANCHOR_CHARS).collect(),
  }
}

/// The byte range, without its line break, of the first failure line that ends past the cut.
fn failure_line_past_cut(text: &str) -> Option<(usize, usize)> {
  let (cut, _) = text.char_indices().nth(MAX_ANCHOR_CHARS)?;
  let mut next = 0;
  for raw in text.split_inclusive('\n') {
    let start = next;
    next += raw.len();
    let line = raw.trim_end_matches(['\r', '\n']);
    let end = start + line.len();
    if end > cut && FAILURE_PREFIXES.iter().any(|prefix| line.starts_with(prefix)) {
      return Some((start, end));
    }
  }
  None
}

/// The text's start, then the line at `start..end`, within the limit. A line too long to share the limit with the
/// start takes all of it.
fn keep_line(text: &str, start: usize, end: usize) -> String {
  let line = &text[start..end];
  let line_chars = line.chars().count();
  let tail = if text[end..].trim().is_empty() { "" } else { "…" };
  let budget = MAX_ANCHOR_CHARS - tail.chars().count();
  // The head's own mark and the line break take two characters.
  if start > 0 && line_chars + 2 <= budget {
    let head: String = text[..start].chars().take(budget - line_chars - 2).collect();
    return format!("{head}{OMITTED}\n{line}{tail}");
  }
  let lead = if start > 0 { "…" } else { "" };
  let room = MAX_ANCHOR_CHARS - lead.chars().count();
  if line_chars + tail.chars().count() <= room {
    return format!("{lead}{line}{tail}");
  }
  let kept: String = line.chars().take(room - 1).collect();
  format!("{lead}{kept}{OMITTED}")
}

#[cfg(test)]
#[path = "example_tests.rs"]
mod tests;
