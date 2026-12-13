//! The judge votes of the opening check. A check whose candidate list is not empty makes `JUDGE_VOTES` independent
//! judge calls on the same input, and each candidate's verdict is the majority of their votes. An empty candidate list
//! makes no call. This module counts the votes; the calls, their reread path and their parallel run are in
//! `cold_read_opening`.

/// The judge calls that one check makes on the same input when a candidate survives code's selection.
pub const JUDGE_VOTES: usize = 3;

/// The judge votes of one check: none when no candidate survived code's selection, else `JUDGE_VOTES`.
pub fn vote_count(candidates: &[String]) -> usize {
  if candidates.is_empty() { 0 } else { JUDGE_VOTES }
}

/// One judge verdict on one candidate, as the judge's answer form writes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
  Pass,
  Fail,
}

impl Verdict {
  /// The verdict's word in the judge's answer form.
  pub fn word(self) -> &'static str {
    match self {
      Verdict::Pass => "PASS",
      Verdict::Fail => "FAIL",
    }
  }
}

/// One candidate's verdict in each vote, in vote order, and the majority verdict that the check takes.
#[derive(Debug, PartialEq, Eq)]
pub struct CandidateVote {
  pub term: String,
  pub verdicts: Vec<Verdict>,
  pub majority: Verdict,
}

/// The votes on each candidate. `failed_per_vote[i]` holds the candidates that vote `i` failed, as its accepted answer
/// parsed them. A candidate fails when more than half of the votes fail it, so a tie passes; with `JUDGE_VOTES` votes
/// there is no tie.
pub fn tally(candidates: &[String], failed_per_vote: &[Vec<String>]) -> Vec<CandidateVote> {
  candidates
    .iter()
    .map(|term| {
      let verdicts: Vec<Verdict> = failed_per_vote
        .iter()
        .map(|failed| if failed.contains(term) { Verdict::Fail } else { Verdict::Pass })
        .collect();
      let fails = verdicts.iter().filter(|verdict| **verdict == Verdict::Fail).count();
      let majority = if fails * 2 > verdicts.len() { Verdict::Fail } else { Verdict::Pass };
      CandidateVote { term: term.clone(), verdicts, majority }
    })
    .collect()
}

/// The candidates whose majority verdict fails, in candidate order.
pub fn majority_failed(votes: &[CandidateVote]) -> Vec<String> {
  votes.iter().filter(|vote| vote.majority == Verdict::Fail).map(|vote| vote.term.clone()).collect()
}

#[cfg(test)]
mod tests {
  use super::*;

  fn terms(words: &[&str]) -> Vec<String> {
    words.iter().map(|word| word.to_string()).collect()
  }

  #[test]
  fn an_empty_candidate_list_makes_no_judge_vote() {
    assert_eq!(vote_count(&[]), 0);
    assert_eq!(vote_count(&terms(&["这条线"])), JUDGE_VOTES);
    assert!(tally(&[], &[]).is_empty());
    assert!(majority_failed(&tally(&[], &[])).is_empty());
  }

  #[test]
  fn two_fails_of_three_votes_fail_a_candidate() {
    let candidates = terms(&["这条线"]);
    let votes = vec![terms(&["这条线"]), terms(&[]), terms(&["这条线"])];
    let tallied = tally(&candidates, &votes);
    assert_eq!(tallied[0].verdicts, [Verdict::Fail, Verdict::Pass, Verdict::Fail]);
    assert_eq!(tallied[0].majority, Verdict::Fail);
    assert_eq!(majority_failed(&tallied), ["这条线"]);
  }

  #[test]
  fn two_passes_of_three_votes_pass_a_candidate() {
    let candidates = terms(&["放行"]);
    let votes = vec![terms(&[]), terms(&["放行"]), terms(&[])];
    let tallied = tally(&candidates, &votes);
    assert_eq!(tallied[0].verdicts, [Verdict::Pass, Verdict::Fail, Verdict::Pass]);
    assert_eq!(tallied[0].majority, Verdict::Pass);
    assert!(majority_failed(&tallied).is_empty());
  }

  #[test]
  fn each_candidate_takes_its_own_majority_in_candidate_order() {
    // 读意图 fails in two votes and 放行 in one: 读意图 fails and 放行 passes, each by its own 2-1 split.
    let candidates = terms(&["放行", "读意图"]);
    let votes = vec![terms(&["读意图"]), terms(&["放行", "读意图"]), terms(&[])];
    let tallied = tally(&candidates, &votes);
    assert_eq!(tallied[0].majority, Verdict::Pass);
    assert_eq!(tallied[1].majority, Verdict::Fail);
    assert_eq!(majority_failed(&tallied), ["读意图"]);
  }
}
