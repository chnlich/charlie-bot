use std::cell::Cell;

use super::*;

#[test]
fn a_named_word_prints_the_block_label_and_the_named_words() {
  let page = "<p data-rule-text>One two three four five six seven eight nine ten.</p>";
  let mut ask = |_: &str| -> anyhow::Result<String> { Ok("WORDS: nine | ten.".to_owned()) };

  let hint = hint_lines(page, &mut ask).unwrap();

  assert_eq!(
    hint,
    "rule text hint: \"One two three four five six seven eight\" can lose: nine | ten.; the author decides which of \
     them carry behavior\n"
  );
}

#[test]
fn a_none_answer_prints_nothing_and_only_the_first_words_line_counts() {
  let page = "<p data-rule-text>Alpha beta.</p>";
  let mut ask = |_: &str| -> anyhow::Result<String> { Ok("WORDS: none\nPART: none".to_owned()) };

  assert_eq!(hint_lines(page, &mut ask).unwrap(), "");
}

#[test]
fn a_page_without_a_marked_block_makes_no_judge_call() {
  let calls = Cell::new(0);
  let mut ask = |_: &str| -> anyhow::Result<String> {
    calls.set(calls.get() + 1);
    Ok("WORDS: none".to_owned())
  };

  assert_eq!(hint_lines("<p>Plain.</p>", &mut ask).unwrap(), "");
  assert_eq!(calls.get(), 0);
}

#[test]
fn a_block_without_an_answer_is_named_as_not_judged_and_the_others_are_still_judged() {
  let page = "<p data-rule-text>Alpha beta.</p><p data-rule-text>Gamma delta.</p><p data-rule-text>Eps zeta.</p>";
  let mut ask = |block: &str| -> anyhow::Result<String> {
    if block.starts_with("Alpha") {
      anyhow::bail!("no rule_text_judge backend resolvable");
    }
    if block.starts_with("Gamma") {
      return Ok("WORDS: delta.".to_owned());
    }
    Ok("PART: none".to_owned())
  };

  let hint = hint_lines(page, &mut ask).unwrap();

  assert_eq!(
    hint,
    "rule text hint: \"Gamma delta.\" can lose: delta.; the author decides which of them carry behavior\n\
     rule text hint: not judged: \"Alpha beta.\" (no rule_text_judge backend resolvable); \"Eps zeta.\" (the answer has \
     no WORDS: line: \"PART: none\")\n"
  );
}
