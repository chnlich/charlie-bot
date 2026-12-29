//! The wording checks that code runs on a correction rule before it is written: a rule names no known Slack user, holds
//! no link and holds no number. The check that a rule states no fact about one case is a model call, in `correction`.

/// Markers of a link in lowercased text.
const LINK_MARKERS: [&str; 5] = ["://", "www.", ".com", ".org", ".net"];

/// Why code refuses `rule`: the first of name, link and number that it holds, or `None` when it passes. `known_names`
/// are the display names of the Slack users the session's log names. Each name refuses a rule for its whole form and
/// for each of its words of two or more characters, so a given name or a family name alone counts.
pub fn refusal(rule: &str, known_names: &[String]) -> Option<String> {
  let lowered = rule.to_lowercase();
  let mut names = known_names.iter().flat_map(|name| name_forms(name));
  if let Some(name) = names.find(|name| holds_word(&lowered, name)) {
    return Some(format!("the rule names {name}"));
  }
  if LINK_MARKERS.iter().any(|marker| lowered.contains(marker)) {
    return Some("the rule holds a link".to_string());
  }
  rule
    .contains(|character: char| character.is_ascii_digit())
    .then(|| "the rule holds a number".to_string())
}

/// The strings that refuse a rule for one display name: the name itself, then each of its words of two or more
/// characters. A single-letter word such as an initial is no name alone, so it would refuse "a" in any rule.
fn name_forms(name: &str) -> impl Iterator<Item = &str> {
  let words = name.split_whitespace().filter(|word| word.chars().count() >= 2);
  std::iter::once(name.trim()).chain(words)
}

/// Whether `name` occurs in `lowered_text` with no Latin letter or digit touching it on either side. A name inside a longer
/// Latin word does not count; a name joined to Chinese characters does. A name is compared in lowercase, and an empty name
/// matches nothing.
fn holds_word(lowered_text: &str, name: &str) -> bool {
  let needle = name.to_lowercase();
  !needle.is_empty()
    && lowered_text.match_indices(&needle).any(|(start, matched)| {
      let before = lowered_text[..start].chars().next_back();
      let after = lowered_text[start + matched.len()..].chars().next();
      !before.is_some_and(is_latin_word_char) && !after.is_some_and(is_latin_word_char)
    })
}

/// Whether a character continues a Latin word: an ASCII letter or digit, or an accented letter of the Latin blocks.
/// Chinese characters, other scripts and punctuation do not continue one.
fn is_latin_word_char(character: char) -> bool {
  character.is_ascii_alphanumeric()
    || (character.is_alphabetic()
      && matches!(character, '\u{00C0}'..='\u{024F}' | '\u{1E00}'..='\u{1EFF}'))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_rule_with_a_known_name_a_link_or_a_number_is_refused() {
    let names = ["Given Family", "Colleague A", "甲乙"].map(str::to_string);
    for (rule, reason) in [
      ("Tell colleague a that the GPUs wait.", Some("the rule names Colleague A")),
      ("Ask Given to reply first.", Some("the rule names Given")),
      ("Ask family about the queue.", Some("the rule names Family")),
      ("先回复找Given问的人。", Some("the rule names Given")),
      ("让甲乙先看。", Some("the rule names 甲乙")),
      ("Point to https://example.test/runbook.", Some("the rule holds a link")),
      ("Say the queue opens after 9.", Some("the rule holds a number")),
      ("Answer colleagues who ask about the queue.", None),
      ("Say the Givenness queue is open, familyish.", None),
      ("Say when a follow-up fix is still open.", None),
    ] {
      assert_eq!(refusal(rule, &names).as_deref(), reason, "{rule}");
    }
  }
}
