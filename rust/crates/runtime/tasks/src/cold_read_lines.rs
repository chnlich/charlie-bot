//! The lines of a page's visible text. Each raw line is trimmed, the empty lines are dropped and the rest are joined by a
//! line break. A byte range of the raw text moves with the characters it keeps, so a code element's range still covers
//! its text in the joined text.

/// A kept line: its first byte in the raw text, its length, and its first byte in the joined text.
type KeptLine = (usize, usize, usize);

/// Joins the lines of `raw` as the visible text does, and maps each byte range of `raw` to the joined text. A range's
/// start moves to the first kept character at or after it, and its end to the character after the last kept one before
/// it, so a range takes in no line break or whitespace at its edges. A range that keeps no character is dropped.
pub fn join_lines(raw: &str, spans: &[(usize, usize)]) -> (String, Vec<(usize, usize)>) {
  let mut joined = String::new();
  let mut kept: Vec<KeptLine> = Vec::new();
  let mut line_start = 0;
  for line in raw.split('\n') {
    let body = line.trim();
    if !body.is_empty() {
      if !joined.is_empty() {
        joined.push('\n');
      }
      let lead = line.len() - line.trim_start().len();
      kept.push((line_start + lead, body.len(), joined.len()));
      joined.push_str(body);
    }
    line_start += line.len() + 1;
  }
  let mapped = spans
    .iter()
    .filter_map(|&(start, end)| {
      let start = start_in_joined(&kept, start).unwrap_or(joined.len());
      let end = end_in_joined(&kept, end);
      (start < end).then_some((start, end))
    })
    .collect();
  (joined, mapped)
}

/// The joined offset of the first kept character at or after the raw offset `at`.
fn start_in_joined(kept: &[KeptLine], at: usize) -> Option<usize> {
  kept
    .iter()
    .find(|&&(line, len, _)| at < line + len)
    .map(|&(line, _, joined)| joined + at.saturating_sub(line))
}

/// The joined offset after the last kept character before the raw offset `at`.
fn end_in_joined(kept: &[KeptLine], at: usize) -> usize {
  kept
    .iter()
    .take_while(|&&(line, _, _)| line < at)
    .last()
    .map_or(0, |&(line, len, joined)| joined + (at - line).min(len))
}

#[cfg(test)]
mod tests {
  use super::join_lines;

  #[test]
  fn lines_are_trimmed_empty_lines_are_dropped_and_the_rest_are_joined_by_line_breaks() {
    assert_eq!(join_lines("  a \n\n\tb\r\n  \n c", &[]).0, "a\nb\nc");
  }

  #[test]
  fn a_span_moves_with_its_characters_and_takes_in_no_line_break_or_space_at_its_edges() {
    // In "  x/y  \n  z", `x/y` is bytes 2..5 and `z` is byte 10.
    let (joined, spans) = join_lines("  x/y  \n  z", &[(2, 5), (2, 7), (0, 2), (10, 11)]);
    assert_eq!(joined, "x/y\nz");
    // `(2, 7)` takes in the spaces after `x/y` and ends after the `y`; `(0, 2)` keeps no character and is dropped.
    assert_eq!(spans, [(0, 3), (0, 3), (4, 5)]);
  }
}
