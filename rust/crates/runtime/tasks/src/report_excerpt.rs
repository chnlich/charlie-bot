//! The part of a run's conclusion that the run's report quotes. A paragraph is a run of non-blank lines.

use crate::land::review_rebase::UNREVIEWED_PREFIX;
use crate::verify_trailer;

/// The most `char`s an excerpt holds.
const EXCERPT_CHARS: usize = 600;
/// The most `char`s of one mismatch claim.
const CLAIM_CHARS: usize = 100;

/// The excerpt of `conclusion`.
///
/// When the conclusion holds a verify trailer that the first paragraph, cut at the cap, does not show, the excerpt is
/// the trailer, the claim of each mismatch line, then the first paragraph. Otherwise it is the first paragraph, followed
/// by further paragraphs while the last one taken only leads in to the next.
///
/// The trailer stands before every other line so that no verdict line precedes it. The taste gate therefore reads an
/// excerpt of a longer verdict report as incomplete (`verdict_report::is_complete`) and reads the conclusion instead.
///
/// The conclusion's notice of an unreviewed landing ([`unreviewed_line`]) is always in the excerpt, whole. Where the
/// text above does not show it, it follows that text, outside the cap.
pub(crate) fn excerpt(conclusion: &str) -> String {
  let mut paragraphs = paragraphs(conclusion).into_iter();
  let first = paragraphs.next().unwrap_or_default();
  let text = match verify_trailer::last_trailer_line(conclusion) {
    Some(trailer)
      if !cut(&first.join("\n"), EXCERPT_CHARS).lines().any(|l| l.trim() == trailer) =>
    {
      let mut head = trailer.to_string();
      for claim in conclusion.lines().filter_map(mismatch_claim) {
        head.push_str("\n- ");
        head.push_str(&claim);
      }
      format!("{head}\n\n{}", first.join("\n"))
    }
    _ => {
      let mut leading = leads_in(&first);
      let mut taken = vec![first.join("\n")];
      for paragraph in paragraphs {
        if !leading {
          break;
        }
        leading = leads_in(&paragraph);
        taken.push(paragraph.join("\n"));
      }
      taken.join("\n\n")
    }
  };
  let shown = cut(&text, EXCERPT_CHARS);
  let Some(notice) = unreviewed_line(conclusion) else { return shown.to_string() };
  if shown.lines().any(|line| line.trim() == notice) {
    return shown.to_string();
  }
  // Leaving the notice out before the cut keeps a cut piece of it from standing beside the whole line.
  let others = text.lines().filter(|line| line.trim() != notice).collect::<Vec<_>>().join("\n");
  format!("{}\n\n{notice}", cut(&others, EXCERPT_CHARS).trim_end())
}

/// The last line of `text` that is a notice of an unreviewed landing, trimmed. The notice starts the line, after at
/// most a list marker and the marks of bold or code.
pub(crate) fn unreviewed_line(text: &str) -> Option<&str> {
  text.lines().rev().map(str::trim).find(|line| {
    let item = line.trim_start_matches(|c: char| c.is_ascii_digit());
    let item = match item.strip_prefix(['.', ')']) {
      Some(rest) if item.len() < line.len() => rest,
      _ => line.strip_prefix(['-', '+', '*']).filter(|rest| rest.starts_with(' ')).unwrap_or(line),
    };
    item.trim_start_matches([' ', '*', '_', '`']).starts_with(UNREVIEWED_PREFIX)
  })
}

fn paragraphs(text: &str) -> Vec<Vec<&str>> {
  let lines = text.lines().collect::<Vec<_>>();
  lines
    .split(|line| line.trim().is_empty())
    .filter(|paragraph| !paragraph.is_empty())
    .map(<[&str]>::to_vec)
    .collect()
}

/// The first `chars` characters of `text`.
fn cut(text: &str, chars: usize) -> &str {
  text.char_indices().nth(chars).map_or(text, |(end, _)| &text[..end])
}

/// The claim of a mismatch verdict line, its second `|` field.
fn mismatch_claim(line: &str) -> Option<String> {
  let line = line.trim();
  if !(line.starts_with("mismatch |") || line.starts_with("mismatch-approval |")) {
    return None;
  }
  let claim = line.split('|').nth(1)?.trim();
  let short = cut(claim, CLAIM_CHARS);
  Some(if short.len() < claim.len() { format!("{short}…") } else { claim.to_string() })
}

/// Whether a paragraph only introduces the next one: a lone heading, horizontal rule or bold line, or a last line that
/// ends with a colon.
fn leads_in(paragraph: &[&str]) -> bool {
  if let [line] = paragraph {
    let line = line.trim();
    if is_heading(line) || is_rule(line) || is_bold(line) {
      return true;
    }
  }
  paragraph
    .last()
    .is_some_and(|line| line.trim_end().trim_end_matches(['*', '_', '`']).ends_with([':', '：']))
}

fn is_heading(line: &str) -> bool {
  let title = line.trim_start_matches('#');
  (1..=6).contains(&(line.len() - title.len()))
    && (title.is_empty() || title.starts_with([' ', '\t']))
}

fn is_rule(line: &str) -> bool {
  ['-', '*', '_'].into_iter().any(|mark| {
    line.chars().all(|c| c == mark || c.is_whitespace()) && line.matches(mark).count() >= 3
  })
}

fn is_bold(line: &str) -> bool {
  ["**", "__"].into_iter().any(|mark| {
    line
      .strip_prefix(mark)
      .and_then(|rest| rest.strip_suffix(mark))
      .is_some_and(|inner| !inner.is_empty() && !inner.contains(mark))
  })
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_trailer_the_first_paragraph_lacks_leads_the_excerpt() {
    let conclusion =
      "I checked the claims:\n\n- one\n- two\n\nconfirmed | one | a | b\n\nRESULT: clean";
    assert_eq!(excerpt(conclusion), "RESULT: clean\n\nI checked the claims:");
  }

  #[test]
  fn every_mismatch_claim_follows_the_trailer_without_its_evidence() {
    let long = "c".repeat(CLAIM_CHARS + 20);
    let mut conclusion = "Six claims differ.\n\n".to_string();
    for claim in ["one", "two", "three", "four", "five", long.as_str()] {
      conclusion.push_str(&format!("mismatch | {claim} | anchor | evidence\n"));
    }
    conclusion.push_str("RESULT: 6 mismatches (0 approval)\n");
    let short = "c".repeat(CLAIM_CHARS);
    assert_eq!(
      excerpt(&conclusion),
      format!(
        "RESULT: 6 mismatches (0 approval)\n- one\n- two\n- three\n- four\n- five\n- {short}…\n\nSix claims differ."
      )
    );
  }

  #[test]
  fn many_mismatches_stop_at_the_cap() {
    let lines = "mismatch-approval | a claim of some length | anchor | evidence\n".repeat(60);
    let conclusion = format!("Prose.\n\n{lines}RESULT: 60 mismatches (60 approval)");
    assert_eq!(excerpt(&conclusion).chars().count(), EXCERPT_CHARS);
  }

  #[test]
  fn a_lead_in_takes_the_next_paragraph() {
    for conclusion in [
      "## Outcome\n\nThe fix landed.",
      "## Outcome\n\n改动如下：\n\n- one\n- two",
      "---\n\nThe fix landed.",
      "**Outcome**\n\nThe fix landed.",
      "**Changes:**\n\n- one",
    ] {
      assert_eq!(excerpt(&format!("{conclusion}\n\nLater detail.")), conclusion);
    }
  }

  #[test]
  fn a_paragraph_that_states_the_outcome_stands_alone() {
    for first in [
      "The fix landed.",
      "BLOCKED: approve the login.",
      "**Done** and **pushed**",
      "#12 is merged.",
    ] {
      assert_eq!(excerpt(&format!("{first}\n\nMore detail.")), first);
    }
  }

  #[test]
  fn a_trailer_in_the_first_paragraph_is_not_repeated() {
    let first = "confirmed | one | a | b\nRESULT: clean";
    assert_eq!(excerpt(&format!("{first}\n\nNotes.")), first);
  }

  #[test]
  fn the_notice_of_an_unreviewed_landing_follows_the_first_paragraph_whole() {
    let notice = format!("{UNREVIEWED_PREFIX}a.rs (+2 -24), b.rs (+40 -0)");
    for line in [
      notice.clone(),
      format!("`{notice}`"),
      format!("**{notice}**"),
      format!("- `{notice}`"),
      format!("2. {notice}"),
    ] {
      let conclusion = format!("Landed.\n\n{line}\n\nDetail.");
      assert_eq!(excerpt(&conclusion), format!("Landed.\n\n{line}"));
      let first = format!("Landed.\n{line}");
      assert_eq!(excerpt(&format!("{first}\n\nDetail.")), first);
    }
    let long = "界".repeat(EXCERPT_CHARS - 10);
    for conclusion in [format!("{long}\n\n{notice}"), format!("{long}\n{notice}")] {
      assert_eq!(excerpt(&conclusion), format!("{long}\n\n{notice}"));
    }
    let prose = format!("Landed.\n\nThe command prints `{UNREVIEWED_PREFIX}<files>` then.");
    assert_eq!(excerpt(&prose), "Landed.");
  }

  #[test]
  fn paragraphs_end_on_crlf_and_whitespace_only_lines_and_cuts_fall_between_characters() {
    assert_eq!(
      excerpt("\r\nFirst line\r\ncontinued\r\n  \r\nSecond paragraph."),
      "First line\ncontinued"
    );
    assert_eq!(excerpt(&"界".repeat(EXCERPT_CHARS + 1)), "界".repeat(EXCERPT_CHARS));
  }
}
