use super::{MAX_ANCHOR_CHARS, anchor};

#[test]
fn a_long_text_with_no_failure_line_past_the_cut_keeps_its_head() {
  for text in ["é ".repeat(300), format!("fatal: early\n{}", "no error: here ".repeat(30))] {
    let head: String = text.chars().take(MAX_ANCHOR_CHARS).collect();
    assert_eq!(anchor(&text), head);
  }
}

#[test]
fn a_failure_line_longer_than_the_limit_starts_the_example_within_the_limit() {
  let line = format!("error: {}", "é".repeat(300));
  for (text, start) in
    [(format!("preamble\n{line}\nmore"), "…error: é"), (line.clone(), "error: é")]
  {
    let example = anchor(&text);
    assert!(example.starts_with(start), "{example}");
    assert_eq!(example.chars().count(), MAX_ANCHOR_CHARS, "{example}");
  }
}
