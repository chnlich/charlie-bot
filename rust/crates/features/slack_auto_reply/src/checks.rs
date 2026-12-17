//! The wording checks that code runs on a correction rule before it is written: a rule names no known Slack user, holds
//! no link and holds no number. The check that a rule states no fact about one case is a model call, in `correction`.

use std::fmt::{Display, Formatter};

/// Why code refused a rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
  /// The rule names a known Slack user.
  KnownName(String),
  /// The rule holds a link.
  Link,
  /// The rule holds a number.
  Number,
}

impl Display for Refusal {
  fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
    match self {
      Refusal::KnownName(name) => write!(formatter, "the rule names {name}"),
      Refusal::Link => formatter.write_str("the rule holds a link"),
      Refusal::Number => formatter.write_str("the rule holds a number"),
    }
  }
}

/// Markers of a link in lowercased text.
const LINK_MARKERS: [&str; 5] = ["://", "www.", ".com", ".org", ".net"];

/// The first refusal of `rule`, checked in the order name, link, number. `known_names` are the display names of the
/// Slack users the session's log names. Each name refuses a rule for its whole form and for each of its words of two or
/// more characters, so a given name or a family name alone counts.
pub fn check(rule: &str, known_names: &[String]) -> Result<(), Refusal> {
  let lowered = rule.to_lowercase();
  if let Some(form) =
    known_names.iter().flat_map(|name| name_forms(name)).find(|form| holds_word(&lowered, form))
  {
    return Err(Refusal::KnownName(form.to_string()));
  }
  if LINK_MARKERS.iter().any(|marker| lowered.contains(marker)) {
    return Err(Refusal::Link);
  }
  if rule.chars().any(|character| character.is_ascii_digit()) {
    return Err(Refusal::Number);
  }
  Ok(())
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
  if needle.trim().is_empty() {
    return false;
  }
  lowered_text.match_indices(&needle).any(|(start, matched)| {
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

  fn names() -> Vec<String> {
    vec!["Colleague A".to_string()]
  }

  #[test]
  fn a_rule_naming_a_known_user_is_refused_whatever_the_case() {
    assert_eq!(
      check("Tell colleague a that the GPUs wait.", &names()),
      Err(Refusal::KnownName("Colleague A".to_string()))
    );
  }

  #[test]
  fn a_name_inside_a_longer_word_is_not_a_known_user() {
    assert_eq!(check("Answer colleagues who ask about the queue.", &names()), Ok(()));
  }

  #[test]
  fn a_given_or_family_name_alone_is_refused() {
    let names = vec!["Given Family".to_string()];
    assert_eq!(
      check("Ask Given to reply first.", &names),
      Err(Refusal::KnownName("Given".to_string()))
    );
    assert_eq!(
      check("Ask family about the queue.", &names),
      Err(Refusal::KnownName("Family".to_string()))
    );
  }

  #[test]
  fn a_name_joined_to_chinese_characters_is_refused() {
    let names = vec!["Given Family".to_string(), "甲乙".to_string()];
    assert_eq!(
      check("先回复找Given问的人。", &names),
      Err(Refusal::KnownName("Given".to_string()))
    );
    assert_eq!(check("让甲乙先看。", &names), Err(Refusal::KnownName("甲乙".to_string())));
  }

  #[test]
  fn a_name_inside_a_longer_latin_word_is_not_refused() {
    let names = vec!["Given Family".to_string()];
    assert_eq!(check("Say the Givenness queue is open.", &names), Ok(()));
    assert_eq!(check("Say familyish is out.", &names), Ok(()));
  }

  #[test]
  fn a_link_and_a_number_are_each_refused() {
    assert_eq!(check("Point to https://example.test/runbook.", &names()), Err(Refusal::Link));
    assert_eq!(check("Say the queue opens after 9.", &names()), Err(Refusal::Number));
  }

  #[test]
  fn a_general_rule_passes() {
    assert_eq!(check("Say when a follow-up fix is still open.", &names()), Ok(()));
  }
}
