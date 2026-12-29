use super::{OUTPUT_LIMIT_CHARS, withhold_notice};

/// The notice names the output's size, the limit for one output, and that the call already ran.
#[test]
fn the_withhold_notice_names_the_size_the_limit_and_the_call_already_ran() {
  let notice = withhold_notice(20_000, false);
  assert!(notice.starts_with("Output withheld: 20000 characters"), "{notice}");
  assert!(notice.contains(&format!("{OUTPUT_LIMIT_CHARS}-character limit")), "{notice}");
  assert!(notice.contains("The call already ran"), "{notice}");
}

/// The handoff sentence follows the route the turn has: a repo-less worker, or none.
#[test]
fn the_withhold_notice_offers_only_the_route_the_turn_has() {
  let worker = withhold_notice(13_000, true);
  assert!(!worker.contains("`Agent` tool") && worker.contains("script-run"), "{worker}");

  let neither = withhold_notice(13_000, false);
  assert!(!neither.contains("`Agent` tool") && !neither.contains("script-run"), "{neither}");
  assert!(neither.contains("refuses a worker handoff"), "{neither}");
}

/// The notice keeps the list of reads the hook never withholds.
#[test]
fn the_withhold_notice_keeps_the_exempt_reads() {
  let notice = withhold_notice(13_000, true);
  for route in [
    "charliebot session conclusion",
    "charliebot session dialog --from user",
    "memo.md",
    "artifacts/",
  ] {
    assert!(notice.contains(route), "{route}: {notice}");
  }
}
