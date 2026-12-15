//! The candidates that the visible text explains from its own context, so the judge never votes on them. A number in a
//! unit that the text already defined is explained when its sentence gives the number's role. An identifier is
//! explained when a noun phrase names it: in parentheses after a noun phrase that a demonstrative opens, or after a
//! naming phrase and before 的.
//! `cold_read_opening_terms::select` asks each candidate's first occurrence, so one text gets one decision.

use crate::cold_read_identifier::identifier_shaped;
use crate::cold_read_segment::is_han;

/// The characters that end a sentence. A number's role is the wording between the last one and the number.
const SENTENCE_MARKS: [char; 5] = ['。', '！', '？', '；', '\n'];
/// The phrases that introduce an identifier before the noun phrase it names.
const NAMING_PHRASES: [&str; 3] = ["名为", "称为", "叫"];
/// The demonstratives that open a noun phrase of two or three Han characters, as 那 opens 那一轮.
const DEMONSTRATIVES: [char; 6] = ['这', '那', '该', '此', '某', '本'];

/// Whether the visible text explains the candidate `text`, whose first occurrence starts at byte `start`, from its
/// context. `start` is a char boundary of `visible` where `text` stands.
pub fn explained(visible: &str, text: &str, start: usize) -> bool {
  let before = &visible[..start];
  let after = &visible[start + text.len()..];
  number_in_defined_unit(before, text) || identifier_named_by_noun(before, text, after)
}

/// The words of a text that hold digits, dashes, dots and ASCII letters, as `9.5K` or `149–159K`.
/// A dot at a word's edge is the sentence's, so it is trimmed.
fn tokens(text: &str) -> impl Iterator<Item = &str> {
  text
    .split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '–' | '.')))
    .map(|token| token.trim_matches('.'))
    .filter(|token| !token.is_empty())
}

/// The unit of a counted token: a number ending in a digit, then ASCII letters, as `K` in `9.5K`. None for any other
/// token.
fn counted_unit(token: &str) -> Option<&str> {
  let letters = token.find(|c: char| c.is_ascii_alphabetic())?;
  let (number, unit) = token.split_at(letters);
  let number_ok = number.starts_with(|c: char| c.is_ascii_digit())
    && number.ends_with(|c: char| c.is_ascii_digit())
    && number.chars().all(|c| c.is_ascii_digit() || matches!(c, '-' | '–' | '.'));
  (number_ok && unit.chars().all(|c| c.is_ascii_alphabetic())).then_some(unit)
}

/// Whether `text` is a number in a unit that an earlier counted token of `before` also has, and whose sentence gives
/// the number's role. A number in a unit that nothing before it defines stays a candidate.
fn number_in_defined_unit(before: &str, text: &str) -> bool {
  let Some(unit) = tokens(text).next().and_then(counted_unit) else { return false };
  let defined = tokens(before).filter_map(counted_unit).any(|earlier| earlier == unit);
  defined && sentence_gives_role(before)
}

/// Whether the sentence that `before` ends with, from its last sentence mark, holds at least two Han characters: the
/// wording that says what the number counts. A formula such as `61 + 2×59 = ` adds no Han characters, so the wording
/// before its colon counts.
fn sentence_gives_role(before: &str) -> bool {
  let sentence = before.rsplit(|c: char| SENTENCE_MARKS.contains(&c)).next().unwrap_or_default();
  sentence.chars().filter(|&c| is_han(c)).count() >= 2
}

/// Whether `text` is an identifier that a noun phrase names: directly inside parentheses after a noun phrase that a
/// demonstrative opens, or introduced by a naming phrase and followed by 的 and a Han character.
fn identifier_named_by_noun(before: &str, text: &str, after: &str) -> bool {
  if text.contains(char::is_whitespace) || !identifier_shaped(text) {
    return false;
  }
  parenthesized_after_noun(before, after) || named_before_noun(before, after)
}

/// Whether the identifier stands directly inside （） or (), and the Han characters before the opening bracket form
/// a noun phrase that a demonstrative opens: 那一轮, 这条线. A verb before the bracket, as in 已由你定（T1915）, opens none.
fn parenthesized_after_noun(before: &str, after: &str) -> bool {
  let Some(noun) = before.strip_suffix(|c: char| c == '（' || c == '(') else { return false };
  let mut tail: Vec<char> = noun.chars().rev().take_while(|&c| is_han(c)).take(3).collect();
  tail.reverse();
  let opens_noun_phrase =
    [2, 3].iter().any(|&len| tail.len() >= len && DEMONSTRATIVES.contains(&tail[tail.len() - len]));
  opens_noun_phrase && (after.starts_with('）') || after.starts_with(')'))
}

/// Whether a naming phrase, with optional spaces, comes before the identifier, and 的 with a Han character after it.
fn named_before_noun(before: &str, after: &str) -> bool {
  let names = before.trim_end_matches(' ');
  let rest = after.trim_start_matches(' ');
  NAMING_PHRASES.iter().any(|phrase| names.ends_with(phrase))
    && rest.strip_prefix('的').is_some_and(|tail| tail.chars().next().is_some_and(is_han))
}
