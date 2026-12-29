//! The `VERDICT:` lines of a cold read: which verdict the operator's words give on which pull request.
//!
//! The question is the `draft_verdict_question` section of `prompts/cold_read.md`. The reader does not see the card, so
//! it cannot repeat the card's verdict, and this module compares its lines with the card.

use crate::target::{self, Target, Verdict};

const LABEL: &str = "VERDICT:";

/// What one line gives: `owner/repository#number approve`, or `request changes`, with an optional `@commit` after the
/// number.
struct Given<'a> {
  repo: &'a str,
  number: u64,
  commit: Option<&'a str>,
  verdict: Verdict,
}

/// Refuses an `answer` that does not give the verdict of `card`. Every `VERDICT:` line has to have the form of
/// [`Given`], and each one that names the card's pull request has to agree with it.
pub fn check(card: &Target, answer: &str) -> Result<(), String> {
  let Target::Review { repo, number, verdict, commit } = card else {
    return Err("the card is no review verdict".to_string());
  };
  let mut lines = answer.lines().filter_map(verdict_text).peekable();
  if lines.peek().is_none() {
    return Err(format!("the answer has no {LABEL} line"));
  }
  let mut names_the_card = false;
  for line in lines {
    let given = parse(line).ok_or_else(|| format!("\"{LABEL} {line}\" names no verdict"))?;
    if given.number != *number || !given.repo.eq_ignore_ascii_case(repo) {
      continue;
    }
    names_the_card = true;
    if given.verdict != *verdict {
      return Err(format!("they say \"{line}\", and the card is another verdict"));
    }
    if given.commit.is_some_and(|named| !commit.starts_with(&named.to_ascii_lowercase())) {
      let card = target::short_commit(commit);
      return Err(format!("they say \"{line}\", and the card is for commit {card}"));
    }
  }
  if names_the_card {
    Ok(())
  } else {
    Err(format!("they name another pull request than {repo}#{number}"))
  }
}

/// The text after the label of a `VERDICT:` line, without the markup around the line. `None` for a line of prose.
fn verdict_text(line: &str) -> Option<&str> {
  let is_markup = |c: char| c.is_whitespace() || matches!(c, '*' | '`' | '_' | '.');
  line
    .trim_start_matches(|c: char| !c.is_alphabetic())
    .strip_prefix(LABEL)
    .map(|text| text.trim_matches(is_markup))
}

fn parse(text: &str) -> Option<Given<'_>> {
  let (place, words) = text.split_once(char::is_whitespace)?;
  let (repo, number) = place.split_once('#')?;
  let (number, commit) = match number.split_once('@') {
    Some((number, commit)) => (number, Some(commit)),
    None => (number, None),
  };
  let is_number = number.chars().all(|c| c.is_ascii_digit());
  let is_commit =
    commit.is_none_or(|id| !id.is_empty() && id.chars().all(|c| c.is_ascii_hexdigit()));
  if !target::valid_repo(repo) || !is_number || !is_commit {
    return None;
  }
  let verdict = Verdict::from_words(words.trim())?;
  Some(Given { repo, number: number.parse().ok()?, commit, verdict })
}

#[cfg(test)]
mod tests {
  use super::*;

  const COMMIT: &str = "f7bb785ac7f6a4fbd85db831e6ddd0e544ce427c";

  fn card(verdict: Verdict) -> Target {
    Target::review("Owner/repo", 12, verdict, COMMIT).unwrap()
  }

  fn approves(answer: &str) -> Result<(), String> {
    check(&card(Verdict::Approve), answer)
  }

  #[test]
  fn a_line_that_gives_the_cards_verdict_agrees_whatever_markup_surrounds_it() {
    for answer in [
      "The words approve it.\nVERDICT: owner/repo#12 approve\nPASS",
      "VERDICT: OWNER/Repo#12@F7bb785A Approve",
      "**VERDICT: owner/repo#12 approve**",
      "- `VERDICT: owner/repo#12 approve`.",
      "1. __VERDICT: owner/repo#12 approve__",
      "VERDICT: owner/repo#12 approve\nVERDICT: owner/repo#13 request changes",
    ] {
      assert_eq!(approves(answer), Ok(()), "{answer}");
    }
    let changes = "VERDICT: owner/repo#12 request changes";
    assert_eq!(check(&card(Verdict::RequestChanges), changes), Ok(()));
  }

  #[test]
  fn any_other_answer_disagrees() {
    for answer in [
      "They approve it.\nPASS",
      "I would write VERDICT: owner/repo#12 approve",
      "VERDICT: none",
      "VERDICT:",
      "VERDICT: owner/repo#12 request changes",
      "VERDICT: owner/repo#13 approve",
      "VERDICT: owner/other#12 approve",
      "VERDICT: owner/repo#12@ba6c0503 approve",
      "VERDICT: owner/repo#12@ approve",
      "VERDICT: owner/repo#12@main approve",
      "VERDICT: owner/repo#+12 approve",
      "VERDICT: repo#12 approve",
      "VERDICT: owner/repo#12 approve the plan",
      "VERDICT: owner/repo#12 approve\nVERDICT: owner/repo#12 request changes",
      "VERDICT: owner/repo#12 approve\nVERDICT: owner/repo#12@ba6c0503 approve",
      "VERDICT: owner/repo#12 approve\nVERDICT: none",
      "VERDICT: owner/repo#12 approve\nVERDICT: the other one approve",
    ] {
      assert!(approves(answer).is_err(), "{answer}");
    }
  }
}
