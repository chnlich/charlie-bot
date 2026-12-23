//! The own-work question (13) of the reply cold read. The question asks the session's COORDINATES verdict — whether
//! the SESSION GOAL has this session dispatch or lead several separate lines of work that other sessions carry — and
//! the first sentence of the reply that announces new hands-on work which this session itself starts (OWNWORK). A
//! quoted sentence is a finding that tells the session to hand the work to the lead session that owns it, or to open
//! a manager child for it, and to say so in the reply. `COORDINATES: no`, `OWNWORK: none` and a reading that quotes
//! no sentence give no finding.

use anyhow::ensure;
use charliebot_tasks::cold_read_answer;

/// What a quoted own-work sentence tells the session to do.
const OWNWORK_ADVICE: &str = "hand the work to the lead session that owns it, or open a manager child for it, and say so in the reply";

/// The findings of the own-work question's readings: one per quoted sentence. A reading that answers `OWNWORK:
/// none`, or `COORDINATES: no`, lists no sentence; readings that conflict — one none and one sentence — are refused
/// for a reread.
pub(crate) fn findings(readings: &[String]) -> anyhow::Result<Vec<String>> {
  let mut findings = Vec::new();
  let mut none_count = 0;
  for reading in readings {
    let body = match cold_read_answer::before_pass_line(reading) {
      Some(above) => above.trim(),
      None => reading.trim(),
    };
    if body.is_empty() || cold_read_answer::is_none_verdict(body) {
      none_count += 1;
      continue;
    }
    match ownwork_sentence(body) {
      Some(sentence) => {
        findings.push(format!("own-work sentence {sentence:?}; {OWNWORK_ADVICE}"));
      }
      None => none_count += 1,
    }
  }
  ensure!(
    none_count == 0 || findings.is_empty(),
    "own-work readings conflict: lines say both none and a quoted sentence"
  );
  Ok(findings)
}

/// The sentence a reading's `OWNWORK:` line quotes, or `None` when the reading lists none: `OWNWORK: none`, an empty
/// value, or `COORDINATES: no`, which suppresses the finding.
fn ownwork_sentence(body: &str) -> Option<String> {
  let mut coordinates_no = false;
  let mut ownwork = None;
  for line in body.lines() {
    let line = line.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, '*' | '`' | '>'));
    if let Some(value) = line.strip_prefix("COORDINATES:") {
      coordinates_no = label_value(value).trim_end_matches(['.', '。']).eq_ignore_ascii_case("no");
    } else if let Some(value) = line.strip_prefix("OWNWORK:")
      && ownwork.is_none()
    {
      ownwork = Some(label_value(value));
    }
  }
  let sentence = ownwork?;
  if sentence.is_empty() || coordinates_no || cold_read_answer::is_none_verdict(sentence) {
    return None;
  }
  let sentence = unquote(sentence);
  (!sentence.is_empty()).then(|| sentence.to_string())
}

/// The text after a `LABEL:` prefix with the whitespace and markup around it removed.
fn label_value(value: &str) -> &str {
  value.trim_matches(|c: char| c.is_whitespace() || matches!(c, '*' | '`'))
}

/// The sentence without one layer of the quotes that wrap it, when they match.
fn unquote(text: &str) -> &str {
  const QUOTES: [(char, char); 6] =
    [('"', '"'), ('\'', '\''), ('「', '」'), ('『', '』'), ('“', '”'), ('‘', '’')];
  for (open, close) in QUOTES {
    if text.len() > open.len_utf8() + close.len_utf8()
      && text.starts_with(open)
      && text.ends_with(close)
    {
      return &text[open.len_utf8()..text.len() - close.len_utf8()];
    }
  }
  text
}

#[cfg(test)]
mod tests {
  use super::*;

  fn findings_of(readings: &[&str]) -> anyhow::Result<Vec<String>> {
    let readings: Vec<String> = readings.iter().map(|reading| reading.to_string()).collect();
    findings(&readings)
  }

  #[test]
  fn a_quoted_sentence_is_a_finding_with_the_hand_off_instruction() {
    let found = findings_of(&["COORDINATES: yes\nOWNWORK: \"I will edit the host config myself\""])
      .expect("the reading parses");
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("own-work sentence"), "{found:?}");
    assert!(found[0].contains("I will edit the host config myself"), "{found:?}");
    assert!(found[0].contains("manager child"), "{found:?}");
    assert!(found[0].contains("say so in the reply"), "{found:?}");
  }

  #[test]
  fn cjk_quotes_and_a_pass_line_read_the_same_sentence() {
    let found = findings_of(&["COORDINATES: yes\nOWNWORK: 「我现在改主机的 nginx 配置」\nPASS"])
      .expect("the reading parses");
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("我现在改主机的 nginx 配置"), "{found:?}");
    assert!(!found[0].contains('「'), "{found:?}");
  }

  #[test]
  fn ownwork_none_coordinates_no_and_an_empty_value_give_no_finding() {
    for reading in [
      "COORDINATES: yes\nOWNWORK: none",
      "COORDINATES: yes\nOWNWORK: None.",
      "COORDINATES: no\nOWNWORK: \"I will edit the host config myself\"",
      "COORDINATES: yes\nOWNWORK:",
      "PASS",
      "none",
    ] {
      assert_eq!(
        findings_of(&[reading]).expect("the reading parses"),
        Vec::<String>::new(),
        "{reading}"
      );
    }
    assert!(findings_of(&[]).expect("no reading").is_empty());
  }

  #[test]
  fn a_missing_coordinates_line_still_reads_the_quoted_sentence() {
    let found = findings_of(&["OWNWORK: \"I will edit the host config myself\""])
      .expect("the reading parses");
    assert_eq!(found.len(), 1, "{found:?}");
  }

  #[test]
  fn a_none_reading_beside_a_sentence_reading_conflicts() {
    let error = findings_of(&[
      "COORDINATES: yes\nOWNWORK: none",
      "COORDINATES: yes\nOWNWORK: \"I will edit the host config myself\"",
    ])
    .expect_err("the readings conflict");
    assert!(error.to_string().contains("conflict"), "{error}");
  }
}
