//! What a draft's text says that the messages the operator had seen or written do not.
//!
//! Both texts are cut into parts: clauses, at punctuation, brackets, line ends and a dash between spaces. A part counts
//! as shown only when it equals a whole part of a message, so a clause whose meaning a longer one turns around
//! (`restart the node` in `do not restart the node`) is not shown. Addresses and mentions are compared on their own.

use std::collections::{BTreeSet, HashSet};
use std::sync::LazyLock;

use regex::Regex;
use unicode_normalization::UnicodeNormalization;

static TAG: LazyLock<Regex> =
  LazyLock::new(|| pattern(r"^\s*\[AI (?:auto reply|reply, reviewed by [^\]]*)\]\s*"));
/// `[label](address)`, or `[label](<address>)` as a page's text writes it.
static PAGE_LINK: LazyLock<Regex> = LazyLock::new(|| pattern(r"\[([^\[\]]*)\]\(<?[^()<>\s]*>?\)"));
static SLACK_LINK: LazyLock<Regex> = LazyLock::new(|| pattern(r"<https?://[^|>\s]+\|([^>]*)>"));
static ADDRESS: LazyLock<Regex> = LazyLock::new(|| pattern(r"https?://[^\s<>|)\]，。；、]+"));
/// Slack's angle-bracket names: a person, a channel, a group or everyone.
static NAME: LazyLock<Regex> = LazyLock::new(|| pattern(r"<[@#!][^>]*>"));
/// The names that notify people, without the label that may follow the id.
static MENTION: LazyLock<Regex> = LazyLock::new(|| pattern(r"<([@!][^|>]+)(?:\|[^>]*)?>"));
/// The list markers of a line, and the marks of a page comment (`1. ▸`, `↳`).
static LINE_MARKS: LazyLock<Regex> =
  LazyLock::new(|| pattern(r"(?m)^\s*(?:(?:[-*•▸↳]|\d+[.)、])\s+)+"));

fn pattern(source: &str) -> Regex {
  Regex::new(source).expect("a constant pattern compiles")
}

/// The parts, addresses and mentions of `text` that stand in none of the `shown` messages. `None` when less than half
/// of its parts stand there: such a text does not repeat the messages. Addresses and mentions do not count for the
/// half.
pub(crate) fn not_shown(text: &str, shown: &[String]) -> Option<Vec<String>> {
  let known: HashSet<String> =
    shown.iter().flat_map(|message| parts(message)).map(|part| key(&part)).collect();
  let parts = parts(text);
  let total = parts.len();
  let mut new: Vec<String> = parts.into_iter().filter(|part| !known.contains(&key(part))).collect();
  if total == 0 || new.len() * 2 > total {
    return None;
  }
  for names in [addresses, mentions] {
    let known: BTreeSet<String> = shown.iter().flat_map(|message| names(message)).collect();
    new.extend(names(text).difference(&known).cloned());
  }
  Some(new)
}

fn addresses(text: &str) -> BTreeSet<String> {
  let end = ['.', ',', ';', ':', '!', '?'];
  ADDRESS.find_iter(text).map(|found| found.as_str().trim_end_matches(end).to_string()).collect()
}

fn mentions(text: &str) -> BTreeSet<String> {
  MENTION.captures_iter(text).map(|found| format!("<{}>", &found[1])).collect()
}

/// The parts of `text` in order. Its leading tag, addresses, mentions and line marks are left out, and a link stands as
/// its label.
fn parts(text: &str) -> Vec<String> {
  let text = TAG.replace(text, "");
  let text = PAGE_LINK.replace_all(&text, "$1");
  let text = SLACK_LINK.replace_all(&text, "$1");
  let text = NAME.replace_all(&text, "");
  let text = ADDRESS.replace_all(&text, "");
  let text = LINE_MARKS.replace_all(&text, "");
  let mut parts = vec![String::new()];
  let mut before = None;
  let mut rest = text.chars().peekable();
  while let Some(mark) = rest.next() {
    if is_cut(before, mark, rest.peek().copied()) {
      parts.push(String::new());
    } else if let Some(part) = parts.last_mut() {
      part.push(mark);
    }
    before = Some(mark);
  }
  parts.iter().map(|part| part.trim().to_string()).filter(|part| !key(part).is_empty()).collect()
}

/// Whether `mark` ends a part, given the characters around it. A point inside `v1.2` or a dash inside a word does not.
fn is_cut(before: Option<char>, mark: char, after: Option<char>) -> bool {
  match mark {
    '，' | '。' | '；' | '：' | '、' | '！' | '？' | '（' | '）' | '(' | ')' | '[' | ']' | '【'
    | '】' | '\n' => true,
    ',' | '.' | ';' | ':' | '!' | '?' => after
      .is_none_or(|after| after.is_whitespace() || matches!(after, '"' | '\'' | '”' | '’' | '」')),
    '-' | '–' | '—' => {
      before.is_some_and(char::is_whitespace) && after.is_some_and(char::is_whitespace)
    }
    _ => false,
  }
}

/// What two equal parts share: the text without white space, code, emphasis and quotation marks, letter case and
/// character width.
fn key(part: &str) -> String {
  let marks = ['`', '*', '_', '~', '>', '"', '“', '”', '\'', '‘', '’', '「', '」'];
  let kept: String =
    part.nfkc().filter(|mark| !mark.is_whitespace() && !marks.contains(mark)).collect();
  caseless::default_case_fold_str(&kept)
}

#[cfg(test)]
mod tests {
  use super::*;

  const PAGE: &str = "To the room\nThe build is green, and the cache holds 40 GiB (since Monday). See [the run \
                      log](<https://example.test/runs/7>); do not restart the node.\nAsk <@U1> first";
  const TEXT: &str = "[AI auto reply] The build is green,\nand the cache holds `40 GiB` (since Monday).\n\n- See \
                      <https://example.test/runs/7|the run log>;\n- **do not restart the node**.\nAsk <@U1|bo> first";

  fn list(text: &str, shown: &[&str]) -> Option<Vec<String>> {
    not_shown(text, &shown.iter().map(|message| message.to_string()).collect::<Vec<_>>())
  }

  #[test]
  fn a_text_that_was_shown_or_typed_lists_nothing() {
    assert_eq!(list(TEXT, &["Is it done?", PAGE]), Some(Vec::new()));
    let bare_address = |address: &str| format!("The build is green, see {address}, and wait");
    assert_eq!(
      list(&bare_address("https://example.test/a"), &[&bare_address("https://example.test/a.")]),
      Some(Vec::new())
    );
    let comment = "[Artifact comments · /tmp/p.html] (2)\n\n1. ▸ The cache is full\n   ↳ 缓存满了，请清一下\n2. ▸ Q1\n   \
                   ↳ Then restart it";
    assert_eq!(list("缓存满了，请清一下。then restart it", &[comment]), Some(Vec::new()));
  }

  #[test]
  fn a_changed_text_lists_exactly_the_change() {
    for (from, to, new) in [
      ("green,", "green (and it stays so),", "and it stays so"),
      ("40 GiB", "50 GiB", "and the cache holds `50 GiB`"),
      ("first", "first https://example.test/other", "https://example.test/other"),
      ("runs/7", "runs/7*", "https://example.test/runs/7*"),
      ("runs/7", "runs/8", "https://example.test/runs/8"),
      ("first", "<@U2> first", "<@U2>"),
      ("first", "<!here> first", "<!here>"),
      ("do not restart", "restart", "**restart the node**"),
    ] {
      assert!(TEXT.contains(from));
      assert_eq!(list(&TEXT.replace(from, to), &[PAGE]), Some(vec![new.to_string()]), "{to}");
    }
  }

  #[test]
  fn a_text_of_which_less_than_half_was_shown_gets_no_list() {
    assert_eq!(list("one, two", &["one"]), Some(vec!["two".to_string()]));
    assert_eq!(list("one, two, three", &["one"]), None);
    // An address and a mention are no part of the text for the half.
    assert_eq!(list("<@U1> https://example.test/a", &["<@U1> https://example.test/a"]), None);
    assert_eq!(list("", &["one"]), None);
  }
}
