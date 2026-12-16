//! The hold of one `charliebot web status set`: the set stores only when no check holds it.
//!
//! A check holds the set through the lines it prints, and each line names the check and the finding that holds it. A
//! check whose read finds nothing adds no line, so a read that passes cannot hold the set. A held set always prints at
//! least one such line: each hold line here, the FAIL Now lines that `now_claim::check_claims` prints for a claim
//! without a source, or the server's refusal. The server decides the Waiting on you rounds that need a re-read or name
//! no kind (`status.rs`), so a Waiting on you item of that kind is held by the refusal, which names the item. The
//! refusal is printed as the command's error.

use charliebot_tasks::cold_read_advice::{self, GLOSS_HINT};

use crate::now_read::{NowFinding, NowTest};

/// The gloss line that a held status prints: it prints only when a Now finding or a Waiting on you hold is a shorthand
/// that lacks its gloss. `None` when no such finding holds.
pub(crate) fn gloss_hint(now: &[NowFinding], waiting: &[String]) -> Option<&'static str> {
  let now_shorthand = now.iter().any(|finding| finding.test == NowTest::Shorthand);
  (now_shorthand || cold_read_advice::gloss_hint(waiting).is_some()).then_some(GLOSS_HINT)
}

/// The hold lines of the checks, in print order: each Now finding, then each Waiting on you hold, then each Remaining
/// hold. The Waiting on you and Remaining holds arrive as lines that already name their check and finding.
pub(crate) fn hold_lines(now: &[NowFinding], waiting: &[String], remaining: &[String]) -> Vec<String> {
  now.iter().map(NowFinding::refusal_line).chain(waiting.iter().cloned()).chain(remaining.iter().cloned()).collect()
}

/// Whether the set stores: no check holds it, and the Now claims have a source.
pub(crate) fn stores(holds: &[String], claims_have_source: bool) -> bool {
  holds.is_empty() && claims_have_source
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::*;
  use crate::ask_rounds;
  use crate::now_read::NowTest;
  use crate::remaining_rounds;

  #[test]
  fn a_remaining_read_that_passes_holds_nothing_and_stores() {
    let remaining = remaining_rounds::hold_lines(
      &remaining_rounds::ownership_findings("Remaining: yes.\nOWNERSHIP: none").expect("the answer reads"),
    );
    let holds = hold_lines(&[], &[], &remaining);

    assert!(holds.is_empty(), "{holds:?}");
    assert!(stores(&holds, true));
  }

  #[test]
  fn a_waiting_read_that_passes_holds_nothing_and_stores() {
    let item = json!({"text": "Approve the release"});
    let waiting = ask_rounds::holds(&item, "CODES: none", &[]).expect("the answer reads");
    let holds = hold_lines(&[], &waiting, &[]);

    assert!(holds.is_empty(), "{holds:?}");
    assert!(stores(&holds, true));
  }

  #[test]
  fn a_waiting_read_holds_on_its_unknown_code_and_not_on_a_known_word() {
    let item = json!({"text": "Approve the release"});
    let known = ["take off".to_string()];
    let waiting = ask_rounds::holds(&item, "CODES: take off, F12", &known).expect("the answer reads");

    assert_eq!(waiting.len(), 1, "{waiting:?}");
    assert!(waiting[0].ends_with(": F12 stands without a gloss or a readable name"), "{waiting:?}");
  }

  #[test]
  fn a_remaining_finding_holds_with_a_line_that_names_its_check_and_item() {
    let remaining = remaining_rounds::hold_lines(
      &remaining_rounds::ownership_findings("No.\nOWNERSHIP: item 2: the next step belongs to the parent session.")
        .expect("the answer reads"),
    );
    let holds = hold_lines(&[], &[], &remaining);

    assert!(!stores(&holds, true));
    assert!(holds.iter().any(|line| line.contains("Remaining") && line.contains("item 2")), "{holds:?}");
  }

  #[test]
  fn a_waiting_finding_holds_with_a_line_that_names_its_item_and_finding() {
    let item = json!({"text": "Approve the release"});
    let waiting = ask_rounds::holds(&item, "CODES: release train", &[]).expect("the answer reads");
    let holds = hold_lines(&[], &waiting, &[]);

    assert!(!stores(&holds, true));
    assert!(holds.iter().any(|line| line.contains("Approve the release")), "{holds:?}");
  }

  #[test]
  fn a_now_finding_holds_with_a_line_that_quotes_it() {
    let now = [NowFinding { test: NowTest::UserAction, quote: "Pick A or B on the plan page.".to_string() }];
    let holds = hold_lines(&now, &[], &[]);

    assert!(!stores(&holds, true));
    assert!(holds[0].contains("Pick A or B on the plan page."), "{holds:?}");
  }

  #[test]
  fn the_gloss_line_prints_only_for_a_shorthand_finding() {
    let user_action = [NowFinding { test: NowTest::UserAction, quote: "Pick A or B on the plan page.".to_string() }];
    let shorthand = [NowFinding { test: NowTest::Shorthand, quote: "QX-7 stays open.".to_string() }];

    assert_eq!(gloss_hint(&user_action, &[]), None);
    assert_eq!(gloss_hint(&shorthand, &[]), Some(GLOSS_HINT));
  }

  #[test]
  fn the_gloss_line_prints_for_a_shorthand_that_a_waiting_read_holds() {
    let item = json!({"text": "Approve the release"});
    let waiting = ask_rounds::holds(&item, "CODES: F12", &[]).expect("the answer reads");

    assert_eq!(gloss_hint(&[], &waiting), Some(GLOSS_HINT));
    assert_eq!(gloss_hint(&[], &ask_rounds::holds(&item, "CODES: none", &[]).expect("the answer reads")), None);
  }
}
