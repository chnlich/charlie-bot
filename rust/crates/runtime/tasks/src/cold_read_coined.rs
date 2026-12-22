//! The marked terms of an opening. A page marks each term it coins at its first use, in bold or code markup, so code
//! finds every marked term, and each one is a candidate that the judge decides unless the text explains it from its
//! context (`cold_read_context`). Only bold (`b`, `strong`) and code
//! (`code`) markup count. A marked text that is a label ending in a colon, a sentence, or a single Latin letter is no
//! term. The everyday-phrase and dictionary filters do not apply here: a marked everyday phrase or dictionary word is
//! still a term, because the page marked it.

use charliebot_html::{EventKind, StreamEvent, parse_with};
use serde_json::Value;

/// The tags whose text a page marks as a term: bold and code.
const MARK_TAGS: [&str; 3] = ["b", "strong", "code"];
/// The punctuation that makes a marked text a sentence rather than a term.
const SENTENCE_MARKS: [char; 14] =
  ['。', '，', '、', '；', '！', '？', '（', '）', '(', ')', '「', '」', '“', '”'];
/// The most words that a marked Latin term joins.
const MAX_TERM_WORDS: usize = 3;

/// The marked terms of `opening`, its HTML source, in order of first occurrence, each once.
pub fn marked_terms(opening: &str) -> anyhow::Result<Vec<String>> {
  let mut terms: Vec<String> = Vec::new();
  for text in marked_texts(opening)? {
    if is_term(&text) && !terms.contains(&text) {
      terms.push(text);
    }
  }
  Ok(terms)
}

/// Whether a marked text is a term: two or more characters, no label colon and no sentence punctuation, and at most
/// `MAX_TERM_WORDS` words.
fn is_term(text: &str) -> bool {
  text.chars().count() >= 2
    && !text.ends_with([':', '：'])
    && !text.contains(SENTENCE_MARKS)
    && text.split_whitespace().count() <= MAX_TERM_WORDS
}

/// The trimmed text of each outermost marked element of `source`, in order. Text inside a nested mark belongs to the
/// outer one.
fn marked_texts(source: &str) -> anyhow::Result<Vec<String>> {
  let mut texts = Vec::new();
  let mut depth = 0usize;
  let mut current = String::new();
  parse_with(source, true, |event: StreamEvent| match event.kind {
    EventKind::StartTag if is_mark(&event.args) => {
      if depth == 0 {
        current.clear();
      }
      depth += 1;
    }
    EventKind::EndTag if depth > 0 && is_mark(&event.args) => {
      depth -= 1;
      if depth == 0 {
        texts.push(current.trim().to_string());
      }
    }
    EventKind::Data if depth > 0 => {
      if let Value::String(chunk) = &event.args[0] {
        current.push_str(chunk);
      }
    }
    _ => {}
  })?;
  Ok(texts)
}

/// Whether a start or end tag's event names a marking tag.
fn is_mark(args: &Value) -> bool {
  args[0].as_str().is_some_and(|tag| MARK_TAGS.contains(&tag))
}

#[cfg(test)]
mod tests {
  use super::marked_terms;

  #[test]
  fn a_marked_term_is_a_term_even_when_it_is_a_dictionary_word_or_an_everyday_phrase() {
    // 退避 is one word of the pinned dictionary and 设计保持简单 is an everyday phrase: the page marks both, so both are
    // terms for the judge.
    let opening = "<p><b>额度暂停</b>与<b>退避</b>，<code>方向文件</code>，<b>Linear</b>，<code>T1915</code>，\
                   <b>设计保持简单</b></p>";
    assert_eq!(
      marked_terms(opening).unwrap(),
      ["额度暂停", "退避", "方向文件", "Linear", "T1915", "设计保持简单"]
    );
  }

  #[test]
  fn a_label_a_sentence_and_a_single_letter_are_no_term() {
    let opening = "<p><b>结论：</b><b>目的在转述中丢了（3 例）</b><code>A</code><b>B</b><code>charliebot web status set</code></p>";
    assert!(marked_terms(opening).unwrap().is_empty());
  }

  #[test]
  fn only_bold_and_code_markup_marks_a_term() {
    assert!(marked_terms("<p><i>方向文件</i><em>line</em></p>").unwrap().is_empty());
    assert_eq!(marked_terms("<p><strong>strong</strong></p>").unwrap(), ["strong"]);
  }

  #[test]
  fn a_marked_term_is_listed_once_in_order_of_first_occurrence() {
    assert_eq!(
      marked_terms("<b>ext-4</b> <code>ext-4</code> <b>Linear</b>").unwrap(),
      ["ext-4", "Linear"]
    );
  }
}
