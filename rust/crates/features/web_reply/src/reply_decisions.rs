//! The decision sentences of a web reply. The reply cold read's question (9) lists each sentence of the reply that asks
//! the user to decide, with the link that sentence carries. A listed link that is not a decision page is a finding, so the
//! reply is held as a Waiting on you item with such a link is refused. The test is the page genre alone, from
//! `decision_link`: a login row, a sudo request and a draft card do not count here.

use anyhow::{Context, ensure};
use charliebot_services::hooks::PageGenreFn;
use charliebot_tasks::cold_read_answer;

use crate::decision_link;

/// The index in the reply's readings of question (9), the question that lists the decision sentences.
pub(crate) const DECISION_INDEX: usize = 8;

/// The findings of the decision question's readings: one per listed sentence whose link is not a decision page. A line
/// reads `<sentence> | LINK: <link>`, with `none` for a link that is absent. A reading that says `none` lists no sentence.
pub(crate) fn findings(readings: &[String], page_genre: PageGenreFn) -> anyhow::Result<Vec<String>> {
  let mut findings = Vec::new();
  let mut none_count = 0;
  for reading in readings {
    let trimmed = reading.trim();
    if trimmed.is_empty() || (!trimmed.contains("| LINK:") && cold_read_answer::is_none_verdict(trimmed)) {
      none_count += 1;
      continue;
    }
    for line in trimmed.lines().map(str::trim).filter(|line| !line.is_empty()) {
      let (sentence, link) = sentence_and_link(line)?;
      let judged = if link.trim_end_matches('.').eq_ignore_ascii_case("none") {
        Err("has no link".to_string())
      } else {
        decision_link::decision_page_reason(link, page_genre)
      };
      if let Err(reason) = judged {
        findings.push(format!("decision sentence {sentence:?} {reason}"));
      }
    }
  }
  ensure!(
    none_count == 0 || findings.is_empty(),
    "decision readings conflict: lines say both none and a decision sentence"
  );
  Ok(findings)
}

/// The sentence and the link of one listed line: the link follows the line's last `|` as `LINK:`.
fn sentence_and_link(line: &str) -> anyhow::Result<(&str, &str)> {
  let (sentence, link) = line.rsplit_once('|').with_context(|| format!("decision line names no link: {line}"))?;
  let link = link.trim().strip_prefix("LINK:").with_context(|| format!("decision line has no LINK field: {line}"))?;
  let sentence = sentence.trim().trim_start_matches(['-', '•']).trim();
  ensure!(!sentence.is_empty(), "decision line has no sentence: {line}");
  Ok((sentence, link.trim()))
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::test_support::read_page_genre_fixture;

  const PLAN: &str = "/absolute_filepath/srv/charliebot/sessions/s1/artifacts/plan_topic_v1.html";
  const QUESTION: &str = "要不要把 X 改成 Y？";

  fn findings_of(line: &str) -> Vec<String> {
    findings(&[line.to_string()], read_page_genre_fixture).expect("the line parses")
  }

  #[test]
  fn a_decision_page_link_stands() {
    assert!(findings_of(&format!("{QUESTION} | LINK: {PLAN}")).is_empty());
  }

  #[test]
  fn a_login_row_a_sudo_row_or_a_draft_card_is_a_finding() {
    for link in ["/host-auth#login:rancher", "/host-auth#sudo:sr_a1b2c3d4e5f6", "/?session=abc#draft-d1"] {
      let found = findings_of(&format!("{QUESTION} | LINK: {link}"));
      assert_eq!(found.len(), 1, "{link}");
      assert!(found[0].contains("is not a decision page"), "{found:?}");
    }
  }

  #[test]
  fn a_sentence_with_no_link_is_a_finding() {
    assert_eq!(
      findings_of(&format!("{QUESTION} | LINK: none")),
      [format!("decision sentence {QUESTION:?} has no link")]
    );
  }

  #[test]
  fn a_reading_that_lists_no_sentence_holds_nothing() {
    assert!(findings_of("none").is_empty());
    assert!(findings_of("None.").is_empty());
    assert!(findings_of("none. The reply asks the user for no decision.").is_empty());
    assert!(findings_of("无，没有请用户做决定的句子。").is_empty());
    assert!(findings_of("none\nThe reply asks the user for no decision.").is_empty());
    assert!(findings(&[], read_page_genre_fixture).expect("no reading").is_empty());
  }

  #[test]
  fn a_decision_sentence_opening_with_a_negative_word_still_judges_its_link() {
    assert_eq!(
      findings_of("无须再等，直接上线吗？ | LINK: none"),
      ["decision sentence \"无须再等，直接上线吗？\" has no link"]
    );
    assert_eq!(
      findings_of("No, do we deploy now? | LINK: none."),
      ["decision sentence \"No, do we deploy now?\" has no link"]
    );
  }

  #[test]
  fn a_listed_line_without_a_link_field_is_refused_for_a_reread() {
    assert!(findings(&[QUESTION.to_string()], read_page_genre_fixture).is_err());
    assert!(findings(&[format!("{QUESTION} | {PLAN}")], read_page_genre_fixture).is_err());
    assert!(findings(&["none".to_string(), format!("{QUESTION} | LINK: none")], read_page_genre_fixture).is_err());
  }
}
