//! The merge-script line of a spec: a line that tells the worker or the reviewer to land or merge an implement task
//! through a repository merge script (`merge_to_<branch>.sh`, or any `merge_*.sh` or `merge-*.sh`, under any
//! directory). Such a spec lands outside `charliebot land`, so `delivery_mode::validate` refuses it unless `##
//! Delivery` declares `- branch`. Only an imperative that names the script as the route is a match. A line that edits,
//! tests or mentions the script, or that forbids the route, is not.

use std::sync::LazyLock;

use regex::Regex;

/// A repository merge script: an optional directory, then `merge` with `_` or `-` after it, and a `.sh` name. The name
/// starts with `merge` and a separator, so `merge.sh` alone does not match.
const SCRIPT: &str = r"(?:[\w.\-]+/)*merge[_\-][\w.\-]*\.sh";

/// The words that negate the instruction on the same line before its verb, so a forbidding line is not a route.
const NEGATIONS: &[&str] =
  &["not", "never", "don't", "no ", "\u{7981}\u{6b62}", "\u{52ff}", "\u{4e0d}"];

/// The Chinese route words are written as escapes: `经` and `走` precede the script token, and `合入` and `落地` follow
/// it. The tests hold the forms in full.
const CHINESE_VIA: &str = "\u{7ecf}";
const CHINESE_WALK: &str = "\u{8d70}";
const CHINESE_MERGE: &str = "\u{5408}\u{5165}";
const CHINESE_LAND: &str = "\u{843d}\u{5730}";

/// The imperative instruction forms that name a script as the route, in English and Chinese. Only these forms match: a
/// declarative sentence such as "is merged via" names no route to follow. The script token may sit in backticks.
static ROUTE_PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
  [
    format!(r"(?i)\b(?:merge|land)\s+(?:via|through)\s+(?:the\s+|its\s+)?`?{SCRIPT}`?"),
    format!(r"(?i)\b(?:run|use)\s+`?{SCRIPT}`?\s+to\s+(?:merge|land)"),
    format!(r"{CHINESE_VIA}\s*`?{SCRIPT}`?\s*{CHINESE_MERGE}"),
    format!(r"{CHINESE_WALK}\s*`?{SCRIPT}`?\s*(?:{CHINESE_LAND}|{CHINESE_MERGE})"),
  ]
  .iter()
  .map(|pattern| Regex::new(pattern).expect("the route pattern is a valid regular expression"))
  .collect()
});

/// The first line of `spec` that routes a landing or merge through a repository merge script, trimmed, or `None`.
pub fn script_landing_line(spec: &str) -> Option<&str> {
  spec.lines().find(|line| routes_through_script(line)).map(str::trim)
}

/// Whether `line` holds a route match that no negation precedes on the line.
fn routes_through_script(line: &str) -> bool {
  ROUTE_PATTERNS.iter().any(|pattern| {
    pattern.find_iter(line).any(|found| {
      let before = line[..found.start()].to_lowercase();
      !NEGATIONS.iter().any(|word| before.contains(word))
    })
  })
}

#[cfg(test)]
mod tests {
  use crate::delivery_mode;
  use charliebot_store::metadata::TaskType;

  fn spec(section: &str, body: &str) -> String {
    format!(
      "## Goal\nShip.\n\n{section}\n## Required Behavior\n{body}\n\n## Out of Scope\n- (none)\n"
    )
  }

  fn implement_refusal(text: &str) -> Option<String> {
    delivery_mode::validate(text, TaskType::Implement, Some("/repo"), Some("main")).err()
  }

  #[test]
  fn an_imperative_route_through_a_merge_script_without_branch_delivery_is_refused() {
    let routes = [
      "Merge via `scripts/merge_to_dev.sh` once the reviewer approves.",
      "Land via merge_to_main.sh after the review passes.",
      "Merge through `scripts/merge-dev.sh`.",
      "Run `scripts/merge_to_dev.sh` to merge the reviewed branch.",
      "Merge via scripts/merge_to_dev.sh.",
      "Land via nepscript/merge_to_dev.sh.",
      "Use `scripts/merge_to_main.sh` to land the change.",
      "修改完成后经 `scripts/merge_to_dev.sh` 合入。",
      "走 `scripts/merge_to_main.sh` 落地。",
    ];
    for line in routes {
      for section in ["", "## Delivery\n- land\n"] {
        let text = spec(section, line);
        let refusal =
          implement_refusal(&text).unwrap_or_else(|| panic!("{line} with {section:?} is refused"));
        assert!(refusal.contains("## Delivery") && refusal.contains("- branch"), "{refusal}");
        assert!(refusal.contains(line.trim()), "the refusal names the line: {refusal}");
      }
    }
  }

  #[test]
  fn the_same_route_with_branch_delivery_is_accepted() {
    for line in [
      "Merge via `scripts/merge_to_dev.sh` once the reviewer approves.",
      "修改完成后经 `scripts/merge_to_dev.sh` 合入。",
    ] {
      let text = spec("## Delivery\n- branch\n", line);
      assert_eq!(implement_refusal(&text), None, "{line}");
    }
  }

  #[test]
  fn a_declarative_sentence_that_mentions_a_merge_script_is_accepted() {
    for line in [
      "The change is merged via `scripts/merge_to_dev.sh`.",
      "The reviewed change is landed through scripts/merge_to_main.sh by the review run.",
    ] {
      let text = spec("", line);
      assert_eq!(implement_refusal(&text), None, "{line}");
    }
  }

  #[test]
  fn a_spec_that_edits_tests_or_forbids_a_merge_script_is_accepted() {
    for line in [
      "Update `scripts/merge_to_main.sh` to check tokens before it pushes.",
      "In `merge_to_main.sh`, add a lock check.",
      "Test `scripts/merge_to_dev.sh` with a stub `git` on PATH.",
      "Do not merge via `scripts/merge_to_dev.sh`; the review run lands the change.",
      "Never run `merge_to_dev.sh` to merge the branch.",
      "禁止经 `scripts/merge_to_dev.sh` 合入。",
      "The merge_to_dev.sh script is described in docs/release.md.",
      "Reviewer checks that `merge_to_main.sh` still exits 0 on a clean tree.",
    ] {
      let text = spec("", line);
      assert_eq!(implement_refusal(&text), None, "{line}");
    }
  }

  #[test]
  fn a_task_that_never_lands_is_not_refused_for_the_route() {
    let text = spec("", "Merge via `scripts/merge_to_dev.sh` once the reviewer approves.");
    assert_eq!(delivery_mode::validate(&text, TaskType::QuickEdit, None, None), Ok(()));
  }
}
