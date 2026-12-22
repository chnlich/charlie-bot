use super::{OUTPUT_LIMIT_CHARS, withhold_notice};

/// The notice names the output's size, the limit for one output, and that the call already ran.
#[test]
fn the_withhold_notice_names_the_size_the_limit_and_the_call_already_ran() {
  let notice = withhold_notice(20_000, false, false);
  assert!(notice.starts_with("Output withheld: 20000 characters"), "{notice}");
  assert!(notice.contains(&format!("{OUTPUT_LIMIT_CHARS}-character limit")), "{notice}");
  assert!(notice.contains("The call already ran"), "{notice}");
}

/// The handoff sentence follows the routes the turn has: the `Agent` tool, a repo-less worker, or neither.
#[test]
fn the_withhold_notice_offers_only_the_routes_the_turn_has() {
  let both = withhold_notice(13_000, true, true);
  assert!(both.contains("`Agent` tool") && both.contains("script-run"), "{both}");

  let agent_only = withhold_notice(13_000, true, false);
  assert!(
    agent_only.contains("`Agent` tool") && !agent_only.contains("script-run"),
    "{agent_only}"
  );

  let worker_only = withhold_notice(13_000, false, true);
  assert!(
    !worker_only.contains("`Agent` tool") && worker_only.contains("script-run"),
    "{worker_only}"
  );

  let neither = withhold_notice(13_000, false, false);
  assert!(!neither.contains("`Agent` tool") && !neither.contains("script-run"), "{neither}");
  assert!(neither.contains("refuses a worker handoff"), "{neither}");
}

/// The notice keeps the list of reads the hook never withholds.
#[test]
fn the_withhold_notice_keeps_the_exempt_reads() {
  let notice = withhold_notice(13_000, true, true);
  for route in [
    "charliebot session conclusion",
    "charliebot session dialog --from user",
    "memo.md",
    "artifacts/",
  ] {
    assert!(notice.contains(route), "{route}: {notice}");
  }
}
