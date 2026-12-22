//! The advice that the reader checks print with their findings.
//!
//! A code of a `CODES:` line is an identifier or a shorthand. An identifier stands without a readable name. Any other
//! code stands without a gloss or a readable name, and the gloss line prints only when such a finding holds. An ordinary
//! word that the reader does not know carries its own advice: replace it with plain words, or leave it out. The advice
//! never asks for a bracket on a word; a coined label keeps its bracket at its first occurrence.

/// The line that a shorthand finding prints, so the writing agent glosses shorthand at first use from then on.
pub const GLOSS_HINT: &str = "From now on, gloss each shorthand at its first occurrence in every reply, every page and every \
  Waiting on you item you write, as Naming in `prompts/master.md` states.";
/// The advice on a finding about an ordinary word the reader does not know.
pub const PLAIN_WORDS_ADVICE: &str =
  "replace it with plain words, or leave it out; a word the user knows needs no bracket";
/// The advice on a finding about a listed agent-work term, which a gloss does not pass.
pub const AGENT_WORK_ADVICE: &str = "replace it with plain words, the user's own or everyday words";
/// The advice on a finding that tells the user how to undo or change a choice, or invites an objection to one.
pub const UNDO_ADVICE: &str = "name what you chose and what it rests on, and end the account at its outcome and \
  basis; the user raises any change";

/// The tail of a finding about a shorthand code.
const SHORTHAND_TAIL: &str = "stands without a gloss or a readable name";
/// The tail of a finding about an identifier code.
const IDENTIFIER_TAIL: &str = "stands without a readable name";

/// Whether `code` is an identifier: a hex run of seven or more characters with a digit, or a run of digits and marks.
pub fn is_identifier(code: &str) -> bool {
  let hex_run = code.len() >= 7
    && code.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
    && code.chars().any(|c| c.is_ascii_digit());
  let digits =
    !code.is_empty() && code.chars().all(|c| c.is_ascii_digit() || c.is_ascii_punctuation());
  hex_run || digits
}

/// The finding that a listed code makes: an identifier stands without a readable name, and any other code stands without
/// a gloss or a readable name.
pub fn finding_of(code: &str) -> String {
  let tail = if is_identifier(code) { IDENTIFIER_TAIL } else { SHORTHAND_TAIL };
  format!("{code} {tail}")
}

/// The gloss line, when a finding is about a shorthand; `None` when no finding is, so the line does not print.
pub fn gloss_hint(findings: &[String]) -> Option<&'static str> {
  findings.iter().any(|finding| finding.ends_with(SHORTHAND_TAIL)).then_some(GLOSS_HINT)
}

/// The refusal of the shorthand gloss check: every finding, then the gloss line; `None` when there is no finding.
pub fn refusal_of(findings: &[String]) -> Option<String> {
  (!findings.is_empty()).then(|| format!("{}. {GLOSS_HINT}", findings.join("; ")))
}

/// A finding with its advice after it.
pub fn with_advice(finding: &str, advice: &str) -> String {
  format!("{finding}; {advice}")
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn an_identifier_and_a_shorthand_make_different_findings() {
    assert_eq!(finding_of("0a1c1ef"), "0a1c1ef stands without a readable name");
    assert_eq!(finding_of("d5725364-9477"), "d5725364-9477 stands without a readable name");
    assert_eq!(finding_of("F12"), "F12 stands without a gloss or a readable name");
    assert_eq!(finding_of("T1474"), "T1474 stands without a gloss or a readable name");
  }

  #[test]
  fn the_gloss_line_prints_only_for_a_shorthand_finding() {
    assert_eq!(gloss_hint(&[]), None);
    assert_eq!(gloss_hint(&["0a1c1ef stands without a readable name".to_string()]), None);
    assert_eq!(
      gloss_hint(
        &["「读回」is a rule-defined agent term; replace it with plain words".to_string()]
      ),
      None
    );
    assert_eq!(gloss_hint(&[finding_of("F12")]), Some(GLOSS_HINT));
  }
}
