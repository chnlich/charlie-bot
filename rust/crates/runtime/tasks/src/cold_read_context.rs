//! The candidates that the visible text explains from its own context, so the judge never votes on them. A number in a
//! unit that the text already defined is explained when its clause gives the number's role. An identifier is explained
//! when a noun phrase names it: in parentheses directly after a Han character, or after a naming phrase and before 的.
//! `cold_read_opening_terms::select` asks each candidate's first occurrence, so one text gets one decision.

use crate::cold_read_opening_terms::identifier_shaped;
use crate::cold_read_segment::is_han;

/// The characters that end a clause. A number's role is the wording between the last one and the number.
const CLAUSE_MARKS: [char; 19] =
  ['。', '！', '？', '；', '，', '、', '：', ':', ';', ',', '（', '）', '(', ')', '「', '」', '“', '”', '"'];
/// The phrases that introduce an identifier before the noun phrase it names.
const NAMING_PHRASES: [&str; 3] = ["名为", "称为", "叫"];

/// Whether the visible text explains the candidate `text`, whose first occurrence starts at byte `start`, from its
/// context. `start` is a char boundary of `visible` where `text` stands.
pub fn explained(visible: &str, text: &str, start: usize) -> bool {
  let before = &visible[..start];
  let after = &visible[start + text.len()..];
  number_in_defined_unit(before, text) || identifier_named_by_noun(before, text, after)
}

/// The words of a text that hold digits, dashes and ASCII letters, as `61K` or `149–159K`, split from the text's other
/// characters.
fn tokens(text: &str) -> impl Iterator<Item = &str> {
  text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '–')).filter(|token| !token.is_empty())
}

/// The unit of a counted token: digits and dashes, then ASCII letters, as `K` in `149–159K`. None for any other token.
fn counted_unit(token: &str) -> Option<&str> {
  let letters = token.find(|c: char| c.is_ascii_alphabetic())?;
  let (number, unit) = token.split_at(letters);
  let number_ok = number.starts_with(|c: char| c.is_ascii_digit())
    && number.chars().all(|c| c.is_ascii_digit() || c == '-' || c == '–');
  (number_ok && unit.chars().all(|c| c.is_ascii_alphabetic())).then_some(unit)
}

/// Whether `text` is a number in a unit that an earlier counted token of `before` also has, and whose clause gives the
/// number's role. A number in a unit that nothing before it defines stays a candidate.
fn number_in_defined_unit(before: &str, text: &str) -> bool {
  let Some(unit) = tokens(text).next().and_then(counted_unit) else { return false };
  let defined = tokens(before).filter_map(counted_unit).any(|earlier| earlier == unit);
  defined && clause_gives_role(before)
}

/// Whether the clause that `before` ends with, from its last clause mark, holds at least two Han characters: the
/// wording that says what the number counts.
fn clause_gives_role(before: &str) -> bool {
  let clause = before.rsplit(|c: char| CLAUSE_MARKS.contains(&c)).next().unwrap_or_default();
  clause.chars().filter(|&c| is_han(c)).count() >= 2
}

/// Whether `text` is an identifier that a noun phrase names: directly inside parentheses after a Han character, or
/// introduced by a naming phrase and followed by 的 and a Han character.
fn identifier_named_by_noun(before: &str, text: &str, after: &str) -> bool {
  if text.contains(char::is_whitespace) || !identifier_shaped(text) {
    return false;
  }
  parenthesized_after_noun(before, after) || named_before_noun(before, after)
}

/// Whether the identifier stands directly inside （） or (), and the opening bracket follows a Han character.
fn parenthesized_after_noun(before: &str, after: &str) -> bool {
  let Some(noun) = before.strip_suffix(|c: char| c == '（' || c == '(') else { return false };
  noun.chars().next_back().is_some_and(is_han) && (after.starts_with('）') || after.starts_with(')'))
}

/// Whether a naming phrase, with optional spaces, comes before the identifier, and 的 with a Han character after it.
fn named_before_noun(before: &str, after: &str) -> bool {
  let names = before.trim_end_matches(' ');
  let rest = after.trim_start_matches(' ');
  NAMING_PHRASES.iter().any(|phrase| names.ends_with(phrase))
    && rest.strip_prefix('的').is_some_and(|tail| tail.chars().next().is_some_and(is_han))
}
