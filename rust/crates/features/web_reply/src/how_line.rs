//! The `HOW:` line of an item's cold read (`prompts/cold_read.md`, question 8): whether the linked
//! page of a decision with an option that puts a change into use says how that change works. The
//! item rounds read it from the stored answer, so it needs no field of its own.

use charliebot_tasks::cold_read_answer;

/// The label of the answer line.
const HOW_LABEL: &str = "HOW";
/// The parts the question asks for, as a `HOW: missing` line names them.
const PARTS: [&str; 4] = ["NOW", "AFTER", "WHY", "EXAMPLE"];

/// What a read says about how the change works.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum How {
  Shown,
  NoChange,
  /// The parts the page lacks, in the order of `PARTS`.
  Missing(Vec<&'static str>),
}

/// The verdict of the answer's `HOW:` lines. `None` for an answer with no such line, with a line that gives no verdict,
/// or with lines that give different verdicts.
pub(crate) fn how_of(answer: &str) -> Option<How> {
  let mut verdicts = answer.lines().filter_map(verdict_text).map(|text| verdict_of(&text));
  let how = verdicts.next()??;
  verdicts.all(|other| other.as_ref() == Some(&how)).then_some(how)
}

/// The text after the label of a `HOW:` line, under any question number and markup.
fn verdict_text(line: &str) -> Option<String> {
  let plain = line.replace(['*', '`'], "");
  let rest = cold_read_answer::strip_any_question_label(&plain).strip_prefix(HOW_LABEL)?;
  Some(rest.trim_start().strip_prefix([':', '：'])?.trim().to_lowercase())
}

/// The verdict that the lowercase text of a `HOW:` line gives.
fn verdict_of(text: &str) -> Option<How> {
  let mut words = text.split(|c: char| !c.is_ascii_alphabetic()).filter(|word| !word.is_empty());
  match words.next()? {
    "shown" => Some(How::Shown),
    "no" => (words.next()? == "change").then_some(How::NoChange),
    "missing" => {
      let named: Vec<&str> = words.collect();
      let parts: Vec<&'static str> = PARTS
        .into_iter()
        .filter(|part| named.iter().any(|word| word.eq_ignore_ascii_case(part)))
        .collect();
      (!parts.is_empty()).then_some(How::Missing(parts))
    }
    _ => None,
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn the_line_reads_the_same_behind_markup_and_a_full_width_colon() {
    let missing = Some(How::Missing(vec!["WHY", "EXAMPLE"]));
    for line in [
      "HOW: missing WHY, EXAMPLE",
      "**HOW:** missing WHY, EXAMPLE",
      "`HOW: missing WHY, EXAMPLE`",
      "(8) HOW：missing WHY、EXAMPLE。",
    ] {
      assert_eq!(how_of(&format!("Facts.\n{line}\nKIND: takeoff")), missing, "{line}");
    }
    assert_eq!(how_of("HOW: shown"), Some(How::Shown));
    assert_eq!(how_of("HOW: no change."), Some(How::NoChange));
  }

  #[test]
  fn an_answer_without_one_readable_verdict_has_none() {
    for answer in
      ["CODES: none", "HOW: missing", "HOW: perhaps", "HOW: shown\nHOW: missing WHY", "HOW shown"]
    {
      assert_eq!(how_of(answer), None, "{answer}");
    }
  }
}
