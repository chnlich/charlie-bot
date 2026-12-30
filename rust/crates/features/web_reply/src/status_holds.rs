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
pub(crate) fn hold_lines(
  now: &[NowFinding],
  waiting: &[String],
  remaining: &[String],
) -> Vec<String> {
  now
    .iter()
    .map(NowFinding::refusal_line)
    .chain(waiting.iter().cloned())
    .chain(remaining.iter().cloned())
    .collect()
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
  use crate::remaining_rounds::Findings;

  /// The Remaining hold lines of a read whose ownership answer is `answer` and whose split lines name nothing.
  fn remaining_hold(answer: &str) -> Vec<String> {
    remaining_rounds::hold_lines(&Findings {
      ownership: remaining_rounds::ownership_findings(answer).expect("the answer reads"),
      split: Vec::new(),
    })
  }

  #[test]
  fn a_remaining_read_that_passes_holds_nothing_and_stores() {
    let remaining = remaining_hold("Remaining: yes.\nOWNERSHIP: none");
    let holds = hold_lines(&[], &[], &remaining);

    assert!(holds.is_empty(), "{holds:?}");
    assert!(stores(&holds, true));
  }

  #[test]
  fn a_waiting_read_that_passes_holds_nothing_and_stores() {
    let item = json!({"text": "Approve the release"});
    let waiting = ask_rounds::holds(&item, "CODES: none\nHOW: no change", &[], false)
      .expect("the answer reads");
    let holds = hold_lines(&[], &waiting, &[]);

    assert!(holds.is_empty(), "{holds:?}");
    assert!(stores(&holds, true));
  }

  #[test]
  fn a_waiting_read_holds_on_its_unknown_code_and_not_on_a_known_word() {
    let item = json!({"text": "Approve the release"});
    let known = ["take off".to_string()];
    let waiting = ask_rounds::holds(&item, "CODES: take off, F12\nHOW: no change", &known, false)
      .expect("the answer reads");

    assert_eq!(waiting.len(), 1, "{waiting:?}");
    assert!(waiting[0].ends_with(": F12 stands without a gloss or a readable name"), "{waiting:?}");
  }

  #[test]
  fn a_waiting_read_holds_nothing_on_a_term_that_a_glossed_run_of_the_item_ends_with() {
    let item = json!({
      "text": "测试作业往生产实验日志流写数据的口子：修复测速脚本里清凭证那段代码的PR草稿已备好，在草稿卡（发出前给你看的待发卡片）上点发送，就以你的名义开到团队共用分支。",
      "context": "开：PR供人评审，合并后用golden eval测速脚本（大家做速度对比用的那套脚本）跑的代理测试启动时查到凭证就退出，合并仍由你来点。不开：我们自己的会话照样在作业里自己清凭证，别人用这个脚本时口子还在。两次独立评审都干净。现在问是因为草稿刚备好，以你名义开PR要你点。",
    });
    let listing_both =
      ask_rounds::holds(&item, "CODES: 测速脚本, 代理测试\nHOW: no change", &[], false)
        .expect("the answer reads");
    let listing_unglossed_only =
      ask_rounds::holds(&item, "CODES: 代理测试\nHOW: no change", &[], false)
        .expect("the answer reads");

    assert_eq!(listing_both.len(), 1, "{listing_both:?}");
    assert!(
      listing_both[0].ends_with(": 代理测试 stands without a gloss or a readable name"),
      "{listing_both:?}"
    );
    assert_eq!(listing_both, listing_unglossed_only);
  }

  #[test]
  fn a_remaining_finding_holds_with_a_line_that_names_its_check_and_item() {
    let remaining =
      remaining_hold("No.\nOWNERSHIP: item 2: the next step belongs to the parent session.");
    let holds = hold_lines(&[], &[], &remaining);

    assert!(!stores(&holds, true));
    assert!(
      holds.iter().any(|line| line.contains("Remaining") && line.contains("item 2")),
      "{holds:?}"
    );
  }

  #[test]
  fn a_waiting_finding_holds_with_a_line_that_names_its_item_and_finding() {
    let item = json!({"text": "Approve the release"});
    let waiting = ask_rounds::holds(&item, "CODES: release train\nHOW: no change", &[], false)
      .expect("the answer reads");
    let holds = hold_lines(&[], &waiting, &[]);

    assert!(!stores(&holds, true));
    assert!(holds.iter().any(|line| line.contains("Approve the release")), "{holds:?}");
  }

  #[test]
  fn a_now_finding_holds_with_a_line_that_quotes_it() {
    let now = [NowFinding {
      test: NowTest::UserAction,
      quote: "Pick A or B on the plan page.".to_string(),
    }];
    let holds = hold_lines(&now, &[], &[]);

    assert!(!stores(&holds, true));
    assert!(holds[0].contains("Pick A or B on the plan page."), "{holds:?}");
  }

  #[test]
  fn the_gloss_line_prints_only_for_a_shorthand_finding() {
    let user_action = [NowFinding {
      test: NowTest::UserAction,
      quote: "Pick A or B on the plan page.".to_string(),
    }];
    let shorthand =
      [NowFinding { test: NowTest::Shorthand, quote: "QX-7 stays open.".to_string() }];

    assert_eq!(gloss_hint(&user_action, &[]), None);
    assert_eq!(gloss_hint(&shorthand, &[]), Some(GLOSS_HINT));
  }

  #[test]
  fn the_gloss_line_prints_for_a_shorthand_that_a_waiting_read_holds() {
    let item = json!({"text": "Approve the release"});
    let waiting =
      ask_rounds::holds(&item, "CODES: F12\nHOW: no change", &[], false).expect("the answer reads");

    assert_eq!(gloss_hint(&[], &waiting), Some(GLOSS_HINT));
    assert_eq!(
      gloss_hint(
        &[],
        &ask_rounds::holds(&item, "CODES: none\nHOW: no change", &[], false)
          .expect("the answer reads")
      ),
      None
    );
  }
}
