//! The tests that an improve round's write boundary refuses. The `improve-round` profile drops this module
//! (`rust/.config/nextest.toml`). A new test that the boundary refuses goes here.

use super::*;

#[test]
#[ignore = "integration"]
fn a_pr_merge_refuses_a_web_page_change_whose_evidence_lacks_a_window_size() {
  let world =
    MergeWorld::new("web/static/ui.js\nrust/crates/x/src/lib.rs\n", "View: /?session=abc\n");
  world.write_screenshots(1);

  let run = world.merge(&["--evidence-dir", world.evidence.to_str().unwrap(), "5046"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("screenshot"), "{}", run.stderr);
  assert!(
    world.merge_calls().is_empty(),
    "nothing may merge: {}\n{}",
    world.merge_calls().join("\n"),
    run.describe()
  );
  assert!(!world.merge_body.exists(), "no squash message was written");
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_refuses_a_web_page_change_without_a_view_line() {
  let names = shot_names(2);
  let world = MergeWorld::new("web/static/ui.js\n", &body_naming(&names, "before and after.\n"));
  world.write_screenshots(2);
  let record = world.review_record(&names);

  let run = world.merge(&[
    "--evidence-dir",
    world.evidence.to_str().unwrap(),
    "--review-record",
    record.to_str().unwrap(),
    "5046",
  ]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("the body has no View line"), "{}", run.stderr);
  assert!(world.merge_calls().is_empty(), "nothing may merge: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_refuses_a_view_value_that_is_not_a_path_and_query() {
  // A bare word and a value with a scheme and host both fail the value's form, and each refusal names the value.
  for value in ["diff", "https://view.example.invalid/host-auth"] {
    let names = shot_names(2);
    let world =
      MergeWorld::new("web/static/ui.js\n", &body_naming(&names, &format!("\nView: {value}\n")));
    world.write_screenshots(2);
    let record = world.review_record(&names);

    let run = world.merge(&[
      "--evidence-dir",
      world.evidence.to_str().unwrap(),
      "--review-record",
      record.to_str().unwrap(),
      "5046",
    ]);

    assert_eq!(run.code, 2, "{value}: {}", run.describe());
    assert!(run.stderr.contains("PR 5046"), "{value}: {}", run.stderr);
    assert!(run.stderr.contains(&format!("names `{value}`")), "{value}: {}", run.stderr);
    assert!(world.merge_calls().is_empty(), "{value}: nothing may merge: {}", run.describe());
    assert!(!world.merge_body.exists(), "{value}: no squash message was written");
  }
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_refuses_a_web_page_change_whose_review_record_lacks_a_read_of_a_named_screenshot() {
  let names = shot_names(2);
  let world =
    MergeWorld::new("web/static/ui.js\n", &body_naming(&names, "\nView: /?session=abc\n"));
  world.write_screenshots(2);
  let record = world.review_record(&names[1..]);

  let run = world.merge(&[
    "--evidence-dir",
    world.evidence.to_str().unwrap(),
    "--review-record",
    record.to_str().unwrap(),
    "5046",
  ]);

  assert_eq!(run.code, 2, "{}", run.describe());
  let first_shot = shot_names(1).remove(0);
  assert!(run.stderr.contains(&format!("shows no read of {first_shot}")), "{}", run.describe());
  assert!(world.merge_calls().is_empty(), "nothing may merge: {}", run.describe());
  assert!(!world.merge_body.exists(), "no squash message was written");
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_refuses_a_web_page_change_without_a_review_record() {
  let names = shot_names(2);
  let world =
    MergeWorld::new("web/static/ui.js\n", &body_naming(&names, "\nView: /?session=abc\n"));
  world.write_screenshots(2);

  let run = world.merge(&["--evidence-dir", world.evidence.to_str().unwrap(), "5046"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("--review-record"), "{}", run.describe());
  assert!(world.merge_calls().is_empty(), "nothing may merge: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_refuses_the_pre_review_record_that_pr_create_built_and_takes_the_review_record() {
  let names = shot_names(2);
  let body = body_naming(&names, "\nView: /?session=abc\n");
  // pr-create checks the round's screenshots against the pre-review record it builds, and deletes it when it exits.
  let creating = Sandbox::new();
  let (mut env, _gh_log, _home) = post(&creating);
  let clone = web_push_repo(&creating, &env);
  let evidence = creating.dir("evidence");
  write_window_shots(&evidence, 2);
  write_demo(&evidence);
  let body_path = body_file(&creating, "body.md", &body);
  charliebot_recording_review_record(&creating);
  let copy = creating.root().join("pre-review-record.ndjson");
  env.insert("RECORD_COPY".to_string(), copy.display().to_string());
  let created = pr_create_with_evidence(&env, &clone, &body_path, &evidence);
  assert_eq!(created.code, 0, "{}", created.describe());

  // Its reads match the body, so the screenshot check alone would pass it: pr-merge refuses it by its first line.
  let world = MergeWorld::new("web/static/ui.js\n", &body);
  world.write_screenshots(2);
  let pre_review = world.sandbox.root().join("pre-review-record.ndjson");
  std::fs::copy(&copy, &pre_review).expect("the pre-review record is copied");
  let evidence_arg = world.evidence.to_str().unwrap();
  let refused = world.merge(&[
    "--evidence-dir",
    evidence_arg,
    "--review-record",
    pre_review.to_str().unwrap(),
    "5046",
  ]);

  assert_eq!(refused.code, 2, "{}", refused.describe());
  assert!(
    refused.stderr.contains("is a pre-review record that pr-create wrote"),
    "{}",
    refused.describe()
  );
  assert!(world.merge_calls().is_empty(), "nothing may merge: {}", refused.describe());
  assert!(!world.merge_body.exists(), "no squash message was written");

  // The review's own record of the same reads passes in the same world, so the refusal is the record's line alone.
  let review = world.review_record(&names);
  let merged = world.merge(&[
    "--evidence-dir",
    evidence_arg,
    "--review-record",
    review.to_str().unwrap(),
    "5046",
  ]);

  assert_eq!(merged.code, 0, "{}", merged.describe());
  assert_eq!(world.merge_calls().len(), 1, "{}", merged.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_refuses_a_web_page_change_whose_top_level_holds_a_screenshot_the_body_does_not_name()
{
  let names = shot_names(2);
  let world =
    MergeWorld::new("web/static/ui.js\n", &body_naming(&names, "\nView: /?session=abc\n"));
  world.write_screenshots(2);
  // A side shot left at a window size beside the pair: the merge's check accepts it, but the layout does not.
  let first = window_sizes()[0];
  let tray = format!("after-tray-{}-{}.png", first.width, first.height);
  write_png(&world.evidence.join(&tray), first.width, first.height);
  let record = world.review_record(&names);

  let run = world.merge(&[
    "--evidence-dir",
    world.evidence.to_str().unwrap(),
    "--review-record",
    record.to_str().unwrap(),
    "5046",
  ]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains(&tray), "{}", run.describe());
  assert!(world.merge_calls().is_empty(), "nothing may merge: {}", run.describe());
  assert!(!world.merge_body.exists(), "no squash message was written");
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_of_a_non_web_change_needs_no_evidence_directory() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");

  let run = world.merge(&["5046"]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(world.merge_calls(), [world.expected_merge_call()], "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_carries_the_view_line_into_the_squash_message() {
  let names = shot_names(2);
  let world =
    MergeWorld::new("web/static/ui.js\n", &body_naming(&names, "\nView: /?session=abc\n"));
  world.write_screenshots(2);
  let record = world.review_record(&names);

  let run = world.merge(&[
    "--evidence-dir",
    world.evidence.to_str().unwrap(),
    "--review-record",
    record.to_str().unwrap(),
    "5046",
  ]);

  assert_eq!(run.code, 0, "{}", run.describe());
  let calls = world.merge_calls();
  assert_eq!(calls.len(), 1, "{}", run.describe());
  assert!(calls[0].starts_with("pr merge --squash 5046"), "{}", calls[0]);
  assert!(calls[0].contains(&format!("--match-head-commit {}", world.head)), "{}", calls[0]);
  assert!(calls[0].contains("--subject Improve the status panel"), "{}", calls[0]);
  let message = std::fs::read_to_string(&world.merge_body).expect("the squash message was written");
  // The View line moves out of the body copy so the squash commit carries it once.
  assert_eq!(
    message.lines().filter(|line| line.starts_with("View: ")).count(),
    1,
    "each View line lands once: {message}"
  );
  assert!(message.lines().any(|line| line == "View: /?session=abc"), "{message}");
  assert!(
    message.contains("## Evidence"),
    "the pull request body stays in the squash message: {message}"
  );
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_prints_the_pr_number_reviewed_head_merge_commit_and_state_read_back_from_github() {
  let names = shot_names(2);
  let world =
    MergeWorld::new("web/static/ui.js\n", &body_naming(&names, "\nView: /?session=abc\n"));
  world.write_screenshots(2);
  let record = world.review_record(&names);

  let run = world.merge(&[
    "--evidence-dir",
    world.evidence.to_str().unwrap(),
    "--review-record",
    record.to_str().unwrap(),
    "5046",
  ]);

  assert_eq!(run.code, 0, "{}", run.describe());
  // The title and body checks of a web change print nothing on a pass, so stdout is the merge result alone.
  assert_eq!(
    run.stdout,
    format!(
      "PR 5046\nReviewed head: {0}\nGitHub head: {0}\nMerge commit: {MERGE_SHA}\nState: MERGED\n",
      world.head
    ),
    "{}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_whose_readback_does_not_show_the_merge_exits_4_and_claims_no_result() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", CLEAN_BODY);
  world.set_readback("OPEN", &world.head);

  let run = world.merge(&["5046"]);

  assert_eq!(run.code, 4, "{}", run.describe());
  assert!(run.stderr.contains("OPEN"), "the readback's state is named: {}", run.describe());
  // The report carries the readback: GitHub reads the pull request open, so it names no merge commit.
  assert!(
    run.stdout.contains("State: OPEN\n"),
    "the report names the open state: {}",
    run.describe()
  );
  assert!(
    !run.stdout.contains("Merge commit:"),
    "an open pull request names no merge commit: {}",
    run.describe()
  );
  assert_eq!(world.merge_calls().len(), 1, "the merge was sent once: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_whose_merged_head_is_not_the_reviewed_head_exits_4() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", CLEAN_BODY);
  world.set_readback("MERGED", OLDER_SHA);

  let run = world.merge(&["5046"]);

  assert_eq!(run.code, 4, "{}", run.describe());
  assert!(run.stderr.contains(OLDER_SHA), "the merged head is named: {}", run.describe());
  // The report states GitHub's head, which is not the reviewed head, so no reviewed-head merge is claimed.
  assert!(
    run.stdout.contains(&format!("GitHub head: {OLDER_SHA}\n")),
    "the report names GitHub's head: {}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_refuses_a_diff_that_changes_a_claimed_path_and_names_each_claimant() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\nrust/crates/y/src/main.rs\n", CLEAN_BODY);
  let claims = [
    ("rust/crates/x/src/lib.rs", OTHER_CLAIMANT),
    ("rust/crates/y/src/main.rs", OTHER_CLAIMANT_TWO),
  ];
  write_inflight_list(&world.env, &claims);

  let run = world.merge(&["5046"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  for (path, claimant) in claims {
    assert!(
      run.stderr.lines().any(|line| line.contains(path) && line.contains(claimant)),
      "{}",
      run.stderr
    );
  }
  assert!(world.merge_calls().is_empty(), "nothing may merge: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_allows_a_diff_claimed_only_by_its_own_branch_or_not_at_all() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", CLEAN_BODY);
  write_inflight_list(
    &world.env,
    &[("rust/crates/x/src/lib.rs", HEAD_BRANCH), ("docs/unrelated.md", OTHER_CLAIMANT)],
  );

  let run = world.merge(&["5046"]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(world.merge_calls().len(), 1, "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_allows_a_diff_whose_only_claim_is_absent_from_origin_main() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", CLEAN_BODY);
  write_inflight_list_lines(
    &world.env,
    &[format!("rust/crates/x/src/lib.rs\t{OTHER_CLAIMANT}\t{ABSENT_ON_MAIN}")],
  );

  let run = world.merge(&["5046"]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(world.merge_calls().len(), 1, "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_passes_a_claim_whose_merge_with_the_head_is_clean_and_names_it() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", CLEAN_BODY);
  world.push_claimant_branch("rust/crates/x/src/lib.rs");
  write_inflight_list(&world.env, &[("rust/crates/x/src/lib.rs", OTHER_CLAIMANT)]);

  let run = world.merge(&["5046"]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    run.stderr.lines().any(|line| line.contains("claim passed") && line.contains(OTHER_CLAIMANT)),
    "the passed claim names its branch: {}",
    run.stderr
  );
  assert_eq!(world.merge_calls().len(), 1, "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_refuses_a_claim_whose_claimant_branch_origin_lacks_and_names_the_cause() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", CLEAN_BODY);
  const UNPUSHED: &str = "charliebot/task-not-pushed";
  write_inflight_list(&world.env, &[("rust/crates/x/src/lib.rs", UNPUSHED)]);

  let run = world.merge(&["5046"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run.stderr.lines().any(|line| {
      line.contains("rust/crates/x/src/lib.rs")
        && line.contains(UNPUSHED)
        && line.contains("cannot read the claimant ref")
    }),
    "the refusal names the path, the claimant and the cause: {}",
    run.stderr
  );
  assert!(world.merge_calls().is_empty(), "nothing may merge: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_refuses_a_draft_pull_request() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", "## Evidence\nmeasurements pending.\n");
  std::fs::write(&world.pr_draft, "true\n").unwrap();

  let run = world.merge(&["5046"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("a draft waits for its measurements"), "{}", run.describe());
  assert!(world.merge_calls().is_empty(), "nothing may merge: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_refuses_a_pr_without_a_verdict_comment() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  world.set_comments(&["improve-waiting: main repair held by another direction".to_string()]);

  let run = world.merge(&["5046"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("has no review verdict comment"), "{}", run.describe());
  assert!(world.merge_calls().is_empty(), "nothing may merge: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_refuses_a_verdict_that_names_an_older_head() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  world.set_comments(&[verdict_comment(OLDER_SHA, CLEAN_REVIEW)]);

  let run = world.merge(&["5046"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains(OLDER_SHA) && run.stderr.contains(&world.head), "{}", run.describe());
  assert!(world.merge_calls().is_empty(), "nothing may merge: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_refuses_a_verdict_on_the_head_that_reports_findings() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  world.set_comments(&[verdict_comment(&world.head, FINDING_REVIEW)]);

  let run = world.merge(&["5046"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("reports findings"), "{}", run.describe());
  assert!(world.merge_calls().is_empty(), "nothing may merge: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_passes_a_clean_verdict_on_the_head() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");

  let run = world.merge(&["5046"]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(world.merge_calls(), [world.expected_merge_call()], "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_reads_the_newest_verdict_after_a_fix_and_its_rerun() {
  // The round's fix moves the head to the pull request's head, and the rerun of the same review posts a clean verdict
  // on it.
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  world.set_comments(&[
    verdict_comment(OLDER_SHA, FINDING_REVIEW),
    verdict_comment(&world.head, CLEAN_REVIEW),
  ]);

  let run = world.merge(&["5046"]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(world.merge_calls(), [world.expected_merge_call()], "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_refuses_a_round_whose_event_log_reads_a_skill_outside_its_skills_dir() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  let stale = "/synthetic/checkout/skills/improve-worker/SKILL.md";
  world
    .round(&[read_call(stale), read_call(&format!("{ROUND_SKILLS}/writing-style/genres/code.md"))]);

  let run = world.merge(&["5046"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run.stderr.contains(&format!("skill read outside {ROUND_SKILLS}: {stale}")),
    "{}",
    run.describe()
  );
  assert!(world.merge_calls().is_empty(), "nothing may merge:\n{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_refuses_a_review_record_that_reads_a_skill_outside_its_skills_dir() {
  // A host copy of a skill file: a review that reads it has left the round's skills.
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  world.round(&[read_call(&format!("{ROUND_SKILLS}/writing-style/genres/code.md"))]);
  let stale = "~/.claude/skills/writing-style/genres/commits-and-prs.md";
  let review = world.review_events(&[bash_call(&format!("cat {stale}"))]);

  let run = world.merge(&["--review-record", review.to_str().unwrap(), "5046"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run.stderr.contains(&format!("skill read outside {ROUND_SKILLS}: {stale}")),
    "{}",
    run.describe()
  );
  assert!(world.merge_calls().is_empty(), "nothing may merge:\n{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_passes_a_round_and_review_that_read_only_their_skills_dir_and_cite_skills_in_a_commit()
 {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  let kit_rule = format!("{ROUND_SKILLS}/writing-style/genres/code.md");
  world.round(&[
    read_call(&kit_rule),
    bash_call("git commit -m \"docs: cite skills/writing-style/genres/commits-and-prs.md\""),
  ]);
  let review = world.review_events(&[read_call(&kit_rule)]);

  let run = world.merge(&["--review-record", review.to_str().unwrap(), "5046"]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(world.merge_calls(), [world.expected_merge_call()], "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_refuses_a_round_whose_event_log_is_missing() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  std::fs::remove_file(&world.round_events).unwrap();

  let run = world.merge(&["5046"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    world.merge_calls().is_empty(),
    "nothing may merge without the round's event log:\n{}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_outside_a_round_passes_a_clean_change_on_its_evidence_directory_alone() {
  let world =
    MergeWorld::outside_round("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  let kit_rule = format!("{}/writing-style/genres/code.md", world.skills_dir().display());
  world.round(&[read_call(&kit_rule)]);

  let run = world.merge_from_evidence(&["5046"]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(world.merge_calls(), [world.expected_merge_call()], "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_outside_a_round_refuses_a_claimed_path_from_the_claim_directory() {
  let world =
    MergeWorld::outside_round("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  write_claims_into(&world.claims_dir(), &[("rust/crates/x/src/lib.rs", OTHER_CLAIMANT)]);

  let run = world.merge_from_evidence(&["5046"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run
      .stderr
      .lines()
      .any(|line| line.contains("rust/crates/x/src/lib.rs") && line.contains(OTHER_CLAIMANT)),
    "{}",
    run.stderr
  );
  assert!(world.merge_calls().is_empty(), "nothing may merge: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_outside_a_round_refuses_a_stale_skill_read_in_the_evidence_copy() {
  let world =
    MergeWorld::outside_round("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  let stale = "/synthetic/checkout/skills/improve-worker/SKILL.md";
  world.round(&[read_call(stale)]);

  let run = world.merge_from_evidence(&["5046"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  let skills = world.skills_dir().display().to_string();
  assert!(
    run.stderr.contains(&format!("skill read outside {skills}: {stale}")),
    "{}",
    run.describe()
  );
  assert!(world.merge_calls().is_empty(), "nothing may merge:\n{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_outside_a_round_stops_naming_each_fact_its_evidence_directory_lacks() {
  for fact in ["inflight-files.txt", "round-events.ndjson", "kit-revision"] {
    let world = MergeWorld::outside_round(
      "rust/crates/x/src/lib.rs\n",
      "## Evidence\nno screenshot needed.\n",
    );
    let missing = world.evidence.join(fact);
    std::fs::remove_file(&missing).unwrap();

    let run = world.merge_from_evidence(&["5046"]);

    assert_eq!(run.code, 2, "{fact}: {}", run.describe());
    assert!(run.stderr.contains(&missing.display().to_string()), "{fact}: {}", run.describe());
    assert!(world.merge_calls().is_empty(), "{fact}: nothing may merge:\n{}", run.describe());
  }
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_outside_a_round_names_the_kit_revision_whose_skills_the_runner_checkout_lacks() {
  let world =
    MergeWorld::outside_round("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  std::fs::write(world.evidence.join("kit-revision"), format!("{ABSENT_REVISION}\n")).unwrap();

  let run = world.merge_from_evidence(&["5046"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains(ABSENT_REVISION), "{}", run.describe());
  assert!(world.merge_calls().is_empty(), "nothing may merge:\n{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_outside_a_round_refuses_a_skill_read_of_another_kit_revision_in_the_checkout() {
  let world =
    MergeWorld::outside_round("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  // A later kit revision in the same checkout: the evidence still names the first one.
  let later = runner_checkout(&world.sandbox, &world.env, &["a later kit rule\n"]).remove(0);
  let other = world
    .sandbox
    .root()
    .join("improve/runner/bin")
    .join(&later)
    .join("skills/writing-style/genres/code.md");
  world.round(&[read_call(&other.display().to_string())]);

  let run = world.merge_from_evidence(&["5046"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  let skills = world.skills_dir().display().to_string();
  assert!(
    run.stderr.contains(&format!("skill read outside {skills}: {}", other.display())),
    "{}",
    run.describe()
  );
  assert!(world.merge_calls().is_empty(), "nothing may merge:\n{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_outside_a_round_needs_an_evidence_directory() {
  let world =
    MergeWorld::outside_round("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");

  let run = world.merge(&["5046"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("--evidence-dir"), "{}", run.describe());
  assert!(world.merge_calls().is_empty(), "nothing may merge:\n{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_refuses_a_charliebot_without_the_landing_queue_verbs() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  // A binary from an older release has no queue verb: the kit script must refuse rather than merge outside the queue.
  let binary = harness::built_binary("charliebot").display().to_string();
  assert!(!binary.contains('\''), "the binary path carries no quote: {binary}");
  world.sandbox.stub(
    "charliebot",
    &format!("if [[ \"$1 $2\" == 'land queue' ]]; then exit 2; fi\nexec '{binary}' \"$@\"\n"),
  );

  let run = world.merge(&["5046"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run.stderr.contains("land queue acquire"),
    "the missing verb is named: {}",
    run.describe()
  );
  assert!(world.merge_calls().is_empty(), "nothing may merge: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn an_in_round_pr_merge_waits_with_heartbeats_for_the_turn_and_merges_when_it_frees() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  // Another writer holds the turn, so the round's merge must wait in the foreground.
  world.hold_turn("another writer");
  assert_eq!(world.turn_holder().as_deref(), Some("another writer"));
  // A round carries the launching session's CHARLIEBOT_SESSION_ID; its entry must still key on the launch id.
  let mut extra = FAST_QUEUE.to_vec();
  extra.push(("CHARLIEBOT_SESSION_ID", "00000000-0000-4000-8000-000000000010"));

  let run = spawn_merge(world.merge_command(&["5046"], &extra));
  let (name, first_beat) = wait_for_entry(&world, Duration::from_secs(20));
  assert!(name.ends_with("-round-launch"), "the entry carries the launch id: {name}");
  assert!(
    !name.contains("launching-worker-session"),
    "the entry never carries the session id: {name}"
  );
  // The waiter keeps its entry alive while the turn is held, and nothing merges yet.
  let second_beat = wait_for_new_beat(&world, &name, &first_beat, Duration::from_secs(20));
  assert_ne!(second_beat, first_beat, "the heartbeat moved while the turn was held");
  assert!(world.merge_calls().is_empty(), "nothing merges before the turn frees");

  world.delete_ref("refs/land-turn/main");
  let run =
    run.recv_timeout(Duration::from_secs(30)).expect("the merge finishes once the turn frees");
  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(world.merge_calls(), [world.expected_merge_call()], "{}", run.describe());
  assert!(
    world.queue_refs().is_empty(),
    "the merge releases the turn and its entry: {:?}",
    world.queue_refs()
  );
}

#[test]
#[ignore = "integration"]
fn an_in_round_pr_merge_without_a_round_cgroup_exits_naming_the_variable() {
  let mut world =
    MergeWorld::new("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  // round-job.sh starts the merge's holder job only in the cgroup that CHARLIEBOT_SESSION_CGROUP names. Without it the
  // holder never starts: the call relays the launcher's error and exits 2, and nothing merges or queues.
  world.env.remove("CHARLIEBOT_SESSION_CGROUP");

  let run = world.merge(&["5046"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run.stderr.contains("CHARLIEBOT_SESSION_CGROUP is unset"),
    "the error names the variable: {}",
    run.describe()
  );
  assert!(world.merge_calls().is_empty(), "nothing may merge: {}", run.describe());
  assert!(world.queue_refs().is_empty(), "no entry is queued: {:?}", world.queue_refs());
}

#[test]
#[ignore = "integration"]
fn an_in_round_pr_merge_that_reaches_its_bound_removes_its_entry_and_exits_75() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  // No merge is sent at the bound, so GitHub reads the pull request open.
  world.set_readback("OPEN", &world.head);
  world.hold_turn("another writer");
  // A holder's bound is MERGE_TURN_HOLD_BOUND_SECS, which the script passes to the queue verb as --bound.
  let mut extra = FAST_QUEUE.to_vec();
  extra.push(("MERGE_TURN_HOLD_BOUND_SECS", "2"));

  let run = world.merge_with_env(&["5046"], &extra);

  assert_eq!(run.code, 75, "{}", run.describe());
  assert!(run.stderr.contains("did not come within"), "{}", run.describe());
  assert!(world.merge_calls().is_empty(), "nothing may merge: {}", run.describe());
  assert!(world.entry_refs().is_empty(), "the bound removed the entry: {:?}", world.entry_refs());
  assert_eq!(
    world.turn_holder().as_deref(),
    Some("another writer"),
    "another writer's turn is untouched"
  );
}

#[test]
#[ignore = "integration"]
fn an_outside_round_pr_merge_takes_the_turn_merges_and_releases_it() {
  let world =
    MergeWorld::outside_round("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");

  let run = world.merge_from_evidence(&["5046"]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(world.merge_calls(), [world.expected_merge_call()], "{}", run.describe());
  assert!(
    world.queue_refs().is_empty(),
    "the merge releases the turn and its entry: {:?}",
    world.queue_refs()
  );
}

#[test]
#[ignore = "integration"]
fn an_outside_round_pr_merge_without_the_turn_exits_75_and_a_retry_merges_once_the_turn_frees() {
  let world =
    MergeWorld::outside_round("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  // No merge is sent at the bound, so GitHub reads the pull request open.
  world.set_readback("OPEN", &world.head);
  world.hold_turn("another writer");
  let evidence = world.evidence.display().to_string();
  let claims = world.claims_dir().display().to_string();
  let args = ["--claims-dir", claims.as_str(), "--evidence-dir", evidence.as_str(), "5046"];
  // An outside-round call's bound is MERGE_TURN_WAIT_SECS, which the script passes to the queue verb as --bound.
  let mut bounded = FAST_QUEUE.to_vec();
  bounded.push(("MERGE_TURN_WAIT_SECS", "2"));

  let waited = run(&mut world.merge_command(&args, &bounded));

  assert_eq!(waited.code, 75, "{}", waited.describe());
  assert!(waited.stderr.contains("did not come within"), "{}", waited.describe());
  assert!(world.merge_calls().is_empty(), "nothing may merge: {}", waited.describe());
  assert!(world.entry_refs().is_empty(), "the bound removed the entry: {:?}", world.entry_refs());
  assert_eq!(
    world.turn_holder().as_deref(),
    Some("another writer"),
    "another writer's turn is untouched"
  );

  // The caller retries later; the turn is free now, so the retry merges once, and GitHub then reads the merge.
  world.set_readback("MERGED", &world.head);
  world.delete_ref("refs/land-turn/main");
  let retried = run(&mut world.merge_command(&args, &FAST_QUEUE));

  assert_eq!(retried.code, 0, "{}", retried.describe());
  assert_eq!(world.merge_calls(), [world.expected_merge_call()], "{}", retried.describe());
  assert!(
    world.queue_refs().is_empty(),
    "the retry releases the turn and its entry: {:?}",
    world.queue_refs()
  );
}

#[test]
#[ignore = "integration"]
fn a_signalled_in_round_pr_merge_leaves_its_entry_to_the_holder_bound() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  world.hold_turn("another writer");
  // The holder runs in a session of its own, so a cut tool call's signal does not reach it. The holder keeps its place
  // in the queue while the turn is held, and its bound ends it.
  let mut bounded = FAST_QUEUE.to_vec();
  bounded.push(("MERGE_TURN_HOLD_BOUND_SECS", "8"));
  let (name, status) = terminate_waiting_merge(&world, world.merge_command(&["5046"], &bounded));
  assert_eq!(status.code(), Some(143), "the shell exits through its TERM trap");
  assert!(!world.entry_refs().is_empty(), "the cut removed the holder's entry {name}");
  let start = Instant::now();
  while !world.entry_refs().is_empty() {
    assert!(
      start.elapsed() < Duration::from_secs(20),
      "the holder's bound did not remove the entry {name}"
    );
    std::thread::sleep(Duration::from_millis(50));
  }
  assert!(world.merge_calls().is_empty(), "nothing may merge: {:?}", world.merge_calls());
  assert_eq!(
    world.turn_holder().as_deref(),
    Some("another writer"),
    "another writer's turn is untouched"
  );
}

#[test]
#[ignore = "integration"]
fn an_in_round_pr_merge_removes_its_temp_directory_on_success() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");

  let run = world.merge_with_env(&["5046"], &FAST_QUEUE);

  assert_eq!(run.code, 0, "{}", run.describe());
  world.assert_temp_dirs_removed(&run.describe());
}

#[test]
#[ignore = "integration"]
fn an_in_round_pr_merge_removes_its_temp_directory_when_github_refuses_the_merge() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  // GitHub refused the merge, so the pull request reads open after it: no merged readback counts as the merge.
  world.set_readback("OPEN", &world.head);
  let mut extra = FAST_QUEUE.to_vec();
  extra.push(("GH_MERGE_REFUSED", "1"));

  let run = world.merge_with_env(&["5046"], &extra);

  assert_eq!(run.code, 1, "gh's refusal status is the script's: {}", run.describe());
  assert_eq!(world.merge_calls().len(), 1, "the refused merge was sent once: {}", run.describe());
  assert!(
    world.queue_refs().is_empty(),
    "the refusal releases the turn and its entry: {:?}",
    world.queue_refs()
  );
  world.assert_temp_dirs_removed(&run.describe());
}

#[test]
#[ignore = "integration"]
fn an_in_round_pr_merge_removes_its_temp_directory_at_the_bound_exit_75() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  // No merge is sent at the bound, so GitHub reads the pull request open.
  world.set_readback("OPEN", &world.head);
  world.hold_turn("another writer");
  // A holder's bound is MERGE_TURN_HOLD_BOUND_SECS, which the script passes to the queue verb as --bound.
  let mut bounded = FAST_QUEUE.to_vec();
  bounded.push(("MERGE_TURN_HOLD_BOUND_SECS", "2"));

  let run = world.merge_with_env(&["5046"], &bounded);

  assert_eq!(run.code, 75, "{}", run.describe());
  assert!(world.merge_calls().is_empty(), "nothing may merge: {}", run.describe());
  world.assert_temp_dirs_removed(&run.describe());
}

#[test]
#[ignore = "integration"]
fn a_signalled_in_round_pr_merge_leaves_its_temp_directory_to_the_holder_bound() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  world.hold_turn("another writer");
  let mut bounded = FAST_QUEUE.to_vec();
  bounded.push(("MERGE_TURN_HOLD_BOUND_SECS", "8"));

  let (_, status) = terminate_waiting_merge(&world, world.merge_command(&["5046"], &bounded));

  assert_eq!(status.code(), Some(143), "the shell exits through its TERM trap");
  assert!(!world.holder_result_written(), "the holder wrote its result before its bound");
  // The holder writes its result last, after its temp directory and its entry are gone (merge-turn.sh): the done
  // marker says both are gone.
  let start = Instant::now();
  while !world.holder_result_written() {
    assert!(
      start.elapsed() < Duration::from_secs(20),
      "the holder did not reach its bound with a result"
    );
    std::thread::sleep(Duration::from_millis(50));
  }
  world.assert_temp_dirs_removed("the holder's bound");
}

#[test]
#[ignore = "integration"]
fn an_outside_round_pr_merge_removes_its_temp_directory_on_success() {
  let world =
    MergeWorld::outside_round("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");

  let run = world.merge_from_evidence_with_env(&["5046"], &FAST_QUEUE);

  assert_eq!(run.code, 0, "{}", run.describe());
  world.assert_temp_dirs_removed(&run.describe());
}

#[test]
#[ignore = "integration"]
fn an_outside_round_pr_merge_removes_its_temp_directory_when_github_refuses_the_merge() {
  let world =
    MergeWorld::outside_round("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  // GitHub refused the merge, so the pull request reads open after it: no merged readback counts as the merge.
  world.set_readback("OPEN", &world.head);
  let mut extra = FAST_QUEUE.to_vec();
  extra.push(("GH_MERGE_REFUSED", "1"));

  let run = world.merge_from_evidence_with_env(&["5046"], &extra);

  assert_eq!(run.code, 1, "gh's refusal status is the script's: {}", run.describe());
  assert_eq!(world.merge_calls().len(), 1, "the refused merge was sent once: {}", run.describe());
  assert!(
    world.queue_refs().is_empty(),
    "the refusal releases the turn and its entry: {:?}",
    world.queue_refs()
  );
  world.assert_temp_dirs_removed(&run.describe());
}

#[test]
#[ignore = "integration"]
fn an_outside_round_pr_merge_removes_its_temp_directory_at_the_bound_exit_75() {
  let world =
    MergeWorld::outside_round("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  // No merge is sent at the bound, so GitHub reads the pull request open.
  world.set_readback("OPEN", &world.head);
  world.hold_turn("another writer");
  // An outside-round call's bound is MERGE_TURN_WAIT_SECS, which the script passes to the queue verb as --bound.
  let mut bounded = FAST_QUEUE.to_vec();
  bounded.push(("MERGE_TURN_WAIT_SECS", "2"));

  let run = world.merge_from_evidence_with_env(&["5046"], &bounded);

  assert_eq!(run.code, 75, "{}", run.describe());
  assert!(world.merge_calls().is_empty(), "nothing may merge: {}", run.describe());
  world.assert_temp_dirs_removed(&run.describe());
}

#[test]
#[ignore = "integration"]
fn a_signalled_outside_round_pr_merge_removes_its_temp_directory() {
  let world =
    MergeWorld::outside_round("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  world.hold_turn("another writer");
  let evidence = world.evidence.display().to_string();
  let claims = world.claims_dir().display().to_string();
  let args = ["--claims-dir", claims.as_str(), "--evidence-dir", evidence.as_str(), "5046"];

  let (_, status) = terminate_waiting_merge(&world, world.merge_command(&args, &FAST_QUEUE));

  assert_eq!(status.code(), Some(143), "the shell exits through its TERM trap");
  world.assert_temp_dirs_removed("a TERM signal");
}

#[test]
#[ignore = "integration"]
fn an_in_round_pr_merge_reenters_at_an_existing_entrys_original_key() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  world.hold_turn("another writer");
  // The entry is already waiting at a key older than the head's check completion: a repeated call keeps that place.
  let original = world.hold_entry("1700000000000");
  let run = spawn_merge(world.merge_command(&["5046"], &FAST_QUEUE));
  wait_for_new_beat(&world, &original, "0".repeat(40).as_str(), Duration::from_secs(20));
  assert_eq!(
    world.entry_refs().len(),
    1,
    "the repeated call keeps one entry: {:?}",
    world.entry_refs()
  );
  assert_eq!(world.entry_refs()[0].0, original, "the entry keeps its original key");

  world.delete_ref("refs/land-turn/main");
  let run =
    run.recv_timeout(Duration::from_secs(30)).expect("the merge finishes once the turn frees");
  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(world.merge_calls(), [world.expected_merge_call()], "{}", run.describe());
  assert!(
    world.queue_refs().is_empty(),
    "the merge releases the turn and its entry: {:?}",
    world.queue_refs()
  );
}

#[test]
#[ignore = "integration"]
fn an_in_round_pr_merge_reenters_at_its_original_key_after_its_entry_disappears() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  world.hold_turn("another writer");
  let run = spawn_merge(world.merge_command(&["5046"], &FAST_QUEUE));
  let (name, _) = wait_for_entry(&world, Duration::from_secs(20));
  // A prune removes the entry, as a stalled push past the 180 s heartbeat limit would.
  world.delete_ref(&name);
  wait_for_named_entry(&world, &name, Duration::from_secs(20));

  world.delete_ref("refs/land-turn/main");
  let run =
    run.recv_timeout(Duration::from_secs(30)).expect("the merge finishes once the turn frees");
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    run.stderr.contains("re-entered at its original key"),
    "the re-entry is stated in the output: {}",
    run.describe()
  );
  assert_eq!(world.merge_calls(), [world.expected_merge_call()], "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_merge_outside_a_round_resolves_a_relative_evidence_directory_and_names_one_that_does_not_resolve()
 {
  let world =
    MergeWorld::outside_round("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  live_entry_host(&world);
  git_in(&world.env, world.sandbox.root(), &["push", "-q", "origin", "HEAD:refs/pull/5046/head"]);
  let claims = world.claims_dir().display().to_string();
  // The evidence directory is named relative to the clone the entry runs in, and resolves to that clone's evidence.
  let run =
    run_merge_entry(&world, &["--claims-dir", &claims, "--evidence-dir", "evidence", "5046"]);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(world.merge_calls(), [world.expected_merge_call()], "{}", run.describe());
  // A relative path that does not resolve is refused by name, and the refusal says that the path is relative.
  let run = run_merge_entry(
    &world,
    &["--claims-dir", &claims, "--evidence-dir", "no-such-evidence", "5046"],
  );
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run.stderr.contains("no-such-evidence") && run.stderr.contains("relative path"),
    "{}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn a_pr_head_the_clone_lacks_is_named_as_a_missing_object_and_the_entry_fetches_it_for_the_claim_check()
 {
  let mut world =
    MergeWorld::outside_round("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  live_entry_host(&world);
  let origin = world.sandbox.root().join("origin.git");
  // A teammate's clone publishes the pull request's head to origin, and OTHER_CLAIMANT's branch there. The head changes
  // the claimed path; the claimant changes another file, so the two merge clean. This clone never fetches the head.
  let author = world.sandbox.dir("author");
  git_in(
    &world.env,
    world.sandbox.root(),
    &["clone", "-q", origin.to_str().unwrap(), author.to_str().unwrap()],
  );
  git_in(&world.env, &author, &["switch", "-q", "-c", OTHER_CLAIMANT, "origin/main"]);
  std::fs::write(author.join("other.txt"), "other\n").unwrap();
  git_in(&world.env, &author, &["add", "other.txt"]);
  git_in(&world.env, &author, &["commit", "-q", "-m", "other claim"]);
  git_in(
    &world.env,
    &author,
    &["push", "-q", "origin", &format!("HEAD:refs/heads/{OTHER_CLAIMANT}")],
  );
  git_in(&world.env, &author, &["switch", "-q", "-c", "pr-head", "origin/main"]);
  std::fs::create_dir_all(author.join("rust/crates/x/src")).unwrap();
  std::fs::write(author.join("rust/crates/x/src/lib.rs"), "pub fn x() {}\n").unwrap();
  git_in(&world.env, &author, &["add", "rust/crates/x/src/lib.rs"]);
  git_in(&world.env, &author, &["commit", "-q", "-m", "pr head"]);
  git_in(&world.env, &author, &["push", "-q", "origin", "HEAD:refs/pull/5046/head"]);
  let head = git_in(&world.env, &author, &["rev-parse", "HEAD"]);
  world.head = head.clone();
  world.env.insert("GH_HEAD_SHA".to_string(), head.clone());
  world.set_comments(&[verdict_comment(&head, CLEAN_REVIEW)]);
  world.set_readback("MERGED", &head);
  write_claims_into(&world.claims_dir(), &[("rust/crates/x/src/lib.rs", OTHER_CLAIMANT)]);

  // The claim check runs in a clone without the head: it names the missing object and reports no conflict.
  let run = world.merge_from_evidence(&["5046"]);
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains(&format!("missing object {head}")), "{}", run.describe());
  assert!(
    !run.stderr.contains("does not merge clean"),
    "a missing object is no conflict: {}",
    run.describe()
  );
  assert!(world.merge_calls().is_empty(), "nothing merged: {}", run.describe());

  // The entry fetches the pull request's head into the clone, and the same claim check then passes.
  let evidence = world.evidence.display().to_string();
  let claims = world.claims_dir().display().to_string();
  let run =
    run_merge_entry(&world, &["--claims-dir", &claims, "--evidence-dir", &evidence, "5046"]);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stderr.contains("claim passed"), "{}", run.describe());
  assert_eq!(world.merge_calls(), [world.expected_merge_call()], "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_comment_with_a_verdict_head_posts_the_head_line_that_pr_merge_reads() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  let review = world.sandbox.root().join("review.md");
  std::fs::write(&review, CLEAN_REVIEW).unwrap();

  let run = world.comment(&[
    "--verdict-head",
    &world.head,
    "--body-file",
    review.to_str().unwrap(),
    "--repo",
    "chnlich/charlie-bot",
    "5046",
  ]);

  assert_eq!(run.code, 0, "{}", run.describe());
  let posted =
    std::fs::read_to_string(&world.comment_body).expect("the verdict comment was posted");
  assert_eq!(posted, verdict_comment(&world.head, CLEAN_REVIEW), "{}", run.describe());
  let log = gh_log_lines(&world.gh_log);
  let calls: Vec<String> =
    log.iter().filter(|line| line.starts_with("pr comment")).cloned().collect();
  assert_eq!(calls.len(), 1, "{}", run.describe());
  assert!(!calls[0].contains("--verdict-head"), "gh receives no verdict flag: {}", calls[0]);
  assert!(
    log.contains(&"api repos/chnlich/charlie-bot/pulls/5046 --jq .head.sha".to_string()),
    "the verdict head was not read from the pull request the comment names: {log:?}"
  );
  // The comment the round posted is the one the merge reads back: the same head clears the merge.
  world.set_comments(&[posted]);
  let merge = world.merge(&["5046"]);
  assert_eq!(merge.code, 0, "{}", merge.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_comment_refuses_a_verdict_head_that_is_not_the_prs_full_head_and_posts_nothing() {
  // The pull request's head is the sandbox's head commit. Each call names a head that is empty, short, or an older
  // commit's full sha.
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  let review = world.sandbox.root().join("review.md");
  std::fs::write(&review, CLEAN_REVIEW).unwrap();
  let review = review.to_str().unwrap();
  let refusals = [
    ("an empty head", ""),
    ("a short sha", "0123abc"),
    ("a full sha that is not the head", OLDER_SHA),
  ];
  for (case, head) in refusals {
    let run = world.comment(&["--verdict-head", head, "--body-file", review, "5046"]);
    assert_eq!(run.code, 2, "{case}: {}", run.describe());
    assert!(
      run.stderr.contains(&world.head),
      "{case} does not name the pull request's head: {}",
      run.describe()
    );
    assert!(run.stderr.contains(head), "{case} does not name the given head: {}", run.describe());
    assert!(!world.comment_body.exists(), "{case} posted a comment");
  }
  let headless = world.comment(&["--body-file", review, "5046", "--verdict-head"]);
  assert_eq!(headless.code, 2, "{}", headless.describe());
  assert!(headless.stderr.contains("without a head value"), "{}", headless.describe());
  assert!(!world.comment_body.exists(), "a flag without a head posted a comment");
  assert!(
    gh_log_lines(&world.gh_log).iter().all(|line| !line.starts_with("pr comment")),
    "a refused verdict reached gh pr comment"
  );
}

/// A verdict's head is read from the pull request the call names: from the round's repository when the call names no
/// --repo, and the comment goes to that same pull request.
#[test]
#[ignore = "integration"]
fn a_pr_comment_verdict_reads_the_head_of_the_named_pr_in_the_round_repository() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  let review = world.sandbox.root().join("review.md");
  std::fs::write(&review, CLEAN_REVIEW).unwrap();

  let run = world.comment(&[
    "--verdict-head",
    &world.head,
    "--body-file",
    review.to_str().unwrap(),
    "5046",
  ]);
  assert_eq!(run.code, 0, "{}", run.describe());
  let log = gh_log_lines(&world.gh_log);
  assert!(
    log.contains(
      &"api --hostname github.com repos/chnlich/charlie-bot/pulls/5046 --jq .head.sha".to_string()
    ),
    "the verdict head was not read from the named PR in the round repository: {log:?}"
  );
  assert!(
    log.iter().any(|line| line.starts_with(&format!("pr comment 5046 --repo {ROUND_REPOSITORY} "))),
    "the comment did not name the PR and the round repository: {log:?}"
  );
}

#[test]
#[ignore = "integration"]
fn a_web_pr_naming_a_session_the_launch_record_lists_merges_at_pr_merge() {
  let names = shot_names(2);
  let body = body_naming(&names, &format!("\nView: /?session={LIVE_SESSION}\n"));
  let world = MergeWorld::new("web/static/ui.js\n", &body);
  world.write_screenshots(2);
  write_live_sessions(Path::new(&world.env["IMPROVE_LAUNCH_DIR"]), &[LIVE_SESSION]);
  let record = world.review_record(&names);

  let run = world.merge(&[
    "--evidence-dir",
    world.evidence.to_str().unwrap(),
    "--review-record",
    record.to_str().unwrap(),
    "5046",
  ]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(world.merge_calls().len(), 1, "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_web_pr_naming_a_session_the_launch_record_lacks_is_refused_at_pr_merge() {
  let world = MergeWorld::new("web/static/ui.js\n", &format!("View: /?session={ABSENT_SESSION}\n"));
  write_live_sessions(Path::new(&world.env["IMPROVE_LAUNCH_DIR"]), &[LIVE_SESSION]);

  let run = world.merge(&["--evidence-dir", world.evidence.to_str().unwrap(), "5046"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains(ABSENT_SESSION), "the refusal names the session: {}", run.describe());
  assert!(
    run.stderr.contains(RECORD_READ_AT),
    "the refusal names the record's read time: {}",
    run.describe()
  );
  assert!(world.merge_calls().is_empty(), "nothing may merge: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_web_pr_naming_an_encoded_unlisted_session_is_refused_at_pr_merge() {
  let world =
    MergeWorld::new("web/static/ui.js\n", &format!("View: /?%73ession={ABSENT_SESSION}\n"));
  write_live_sessions(Path::new(&world.env["IMPROVE_LAUNCH_DIR"]), &[LIVE_SESSION]);

  let run = world.merge(&["--evidence-dir", world.evidence.to_str().unwrap(), "5046"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains(ABSENT_SESSION), "the refusal names the session: {}", run.describe());
  assert!(
    run.stderr.contains(RECORD_READ_AT),
    "the refusal names the record time: {}",
    run.describe()
  );
  assert!(world.merge_calls().is_empty(), "nothing may merge: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_web_pr_naming_an_unlisted_session_with_the_not_found_marker_merges_at_pr_merge() {
  let names = shot_names(2);
  let body = body_naming(&names, &format!("\nView (not-found): /?session={ABSENT_SESSION}\n"));
  let world = MergeWorld::new("web/static/ui.js\n", &body);
  world.write_screenshots(2);
  write_live_sessions(Path::new(&world.env["IMPROVE_LAUNCH_DIR"]), &[LIVE_SESSION]);
  let record = world.review_record(&names);

  let run = world.merge(&[
    "--evidence-dir",
    world.evidence.to_str().unwrap(),
    "--review-record",
    record.to_str().unwrap(),
    "5046",
  ]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(world.merge_calls().len(), 1, "{}", run.describe());
  let message = std::fs::read_to_string(&world.merge_body).expect("the squash message was written");
  let marked = format!("View (not-found): /?session={ABSENT_SESSION}");
  assert!(
    message.lines().any(|line| line == marked),
    "the squash message carries the marked line: {message}"
  );
}

#[test]
#[ignore = "integration"]
fn a_web_pr_naming_a_listed_session_with_the_not_found_marker_is_refused_at_pr_merge() {
  let world =
    MergeWorld::new("web/static/ui.js\n", &format!("View (not-found): /?session={LIVE_SESSION}\n"));
  write_live_sessions(Path::new(&world.env["IMPROVE_LAUNCH_DIR"]), &[LIVE_SESSION]);

  let run = world.merge(&["--evidence-dir", world.evidence.to_str().unwrap(), "5046"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run.stderr.contains("View (not-found)"),
    "the refusal names the marker: {}",
    run.describe()
  );
  assert!(world.merge_calls().is_empty(), "nothing may merge: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_web_pr_with_an_events_view_of_a_listed_session_merges_at_pr_merge() {
  let names = shot_names(2);
  let body = body_naming(&names, &format!("\nView: /sessions/{LIVE_SESSION}/events?tab=status\n"));
  let world = MergeWorld::new("web/static/ui.js\n", &body);
  world.write_screenshots(2);
  write_live_sessions(Path::new(&world.env["IMPROVE_LAUNCH_DIR"]), &[LIVE_SESSION]);
  let record = world.review_record(&names);

  let run = world.merge(&[
    "--evidence-dir",
    world.evidence.to_str().unwrap(),
    "--review-record",
    record.to_str().unwrap(),
    "5046",
  ]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(world.merge_calls().len(), 1, "{}", run.describe());
  let message = std::fs::read_to_string(&world.merge_body).expect("the squash message was written");
  let view = format!("View: /sessions/{LIVE_SESSION}/events?tab=status");
  assert!(
    message.lines().any(|line| line == view),
    "the squash message carries the events View line: {message}"
  );
}

#[test]
#[ignore = "integration"]
fn a_web_pr_with_an_events_view_of_an_unlisted_session_is_refused_at_pr_merge() {
  let world =
    MergeWorld::new("web/static/ui.js\n", &format!("View: /sessions/{ABSENT_SESSION}/events\n"));
  write_live_sessions(Path::new(&world.env["IMPROVE_LAUNCH_DIR"]), &[LIVE_SESSION]);

  let run = world.merge(&["--evidence-dir", world.evidence.to_str().unwrap(), "5046"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains(ABSENT_SESSION), "the refusal names the session: {}", run.describe());
  assert!(
    run.stderr.contains(RECORD_READ_AT),
    "the refusal names the record's read time: {}",
    run.describe()
  );
  assert!(world.merge_calls().is_empty(), "nothing may merge: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_web_pr_with_a_marked_events_view_of_an_unlisted_session_merges_at_pr_merge() {
  let names = shot_names(2);
  let body =
    body_naming(&names, &format!("\nView (not-found): /sessions/{ABSENT_SESSION}/events\n"));
  let world = MergeWorld::new("web/static/ui.js\n", &body);
  world.write_screenshots(2);
  write_live_sessions(Path::new(&world.env["IMPROVE_LAUNCH_DIR"]), &[LIVE_SESSION]);
  let record = world.review_record(&names);

  let run = world.merge(&[
    "--evidence-dir",
    world.evidence.to_str().unwrap(),
    "--review-record",
    record.to_str().unwrap(),
    "5046",
  ]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(world.merge_calls().len(), 1, "{}", run.describe());
  let message = std::fs::read_to_string(&world.merge_body).expect("the squash message was written");
  let marked = format!("View (not-found): /sessions/{ABSENT_SESSION}/events");
  assert!(
    message.lines().any(|line| line == marked),
    "the squash message carries the marked events line: {message}"
  );
}

#[test]
#[ignore = "integration"]
fn a_web_pr_with_a_second_session_in_an_events_view_is_refused_at_pr_merge() {
  let world = MergeWorld::new(
    "web/static/ui.js\n",
    &format!("View: /sessions/{LIVE_SESSION}/events?session={ABSENT_SESSION}\n"),
  );
  write_live_sessions(Path::new(&world.env["IMPROVE_LAUNCH_DIR"]), &[LIVE_SESSION]);

  let run = world.merge(&["--evidence-dir", world.evidence.to_str().unwrap(), "5046"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run.stderr.contains("names 2 sessions"),
    "the refusal names both sessions: {}",
    run.describe()
  );
  assert!(world.merge_calls().is_empty(), "nothing may merge: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_web_pr_naming_a_session_with_no_launch_record_stops_at_pr_merge() {
  let world = MergeWorld::new("web/static/ui.js\n", &format!("View: /?session={LIVE_SESSION}\n"));
  std::fs::remove_file(Path::new(&world.env["IMPROVE_LAUNCH_DIR"]).join("live-sessions.tsv"))
    .unwrap();

  let run = world.merge(&["--evidence-dir", world.evidence.to_str().unwrap(), "5046"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("no live sessions record"), "the stop is named: {}", run.describe());
  assert!(world.merge_calls().is_empty(), "nothing may merge: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_non_web_pr_naming_a_session_the_launch_record_lacks_merges_at_pr_merge() {
  let world = MergeWorld::new(
    "rust/crates/x/src/lib.rs\n",
    &format!("## Evidence\nView: /?session={ABSENT_SESSION}\n"),
  );
  write_live_sessions(Path::new(&world.env["IMPROVE_LAUNCH_DIR"]), &[LIVE_SESSION]);

  let run = world.merge(&["5046"]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(world.merge_calls(), [world.expected_merge_call()], "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_outside_a_round_refuses_a_session_its_evidence_copy_lacks() {
  let world =
    MergeWorld::outside_round("web/static/ui.js\n", &format!("View: /?session={ABSENT_SESSION}\n"));
  write_live_sessions(&world.evidence, &[LIVE_SESSION]);

  let run = world.merge_from_evidence(&["5046"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains(ABSENT_SESSION), "the refusal names the session: {}", run.describe());
  assert!(
    run.stderr.contains(RECORD_READ_AT),
    "the refusal names the record's read time: {}",
    run.describe()
  );
  assert!(world.merge_calls().is_empty(), "nothing may merge: {}", run.describe());
}

/// A pull request merged from a directory that is no clone: its draft read names the round's repository, so gh receives
/// the same first call as from the clone. The draft refusal ends both runs before any read of the clone's git state.
#[test]
#[ignore = "integration"]
fn a_pr_merge_from_a_directory_outside_any_clone_names_the_round_repository_in_its_first_gh_call() {
  let world =
    MergeWorld::outside_round("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  std::fs::write(&world.pr_draft, "true\n").unwrap();
  // The scratch directory sits beside the sandbox, which is a clone; git may not look above its parent.
  let elsewhere = Sandbox::new();
  let outside_log = elsewhere.root().join("gh-calls-outside.log");
  let mut env = world.env.clone();
  env.insert("GH_CALL_LOG".to_string(), outside_log.display().to_string());
  env.insert(
    "GIT_CEILING_DIRECTORIES".to_string(),
    elsewhere.root().parent().expect("the scratch directory has a parent").display().to_string(),
  );
  let mut outside = harness::command("bash", &env);
  outside
    .arg(github_post())
    .args(["pr-merge", "--claims-dir"])
    .arg(world.claims_dir())
    .args(["--evidence-dir"])
    .arg(&world.evidence)
    .arg("5046");
  let outside_run = run_in(&mut outside, elsewhere.root());
  let mut inside = harness::command("bash", &world.env);
  inside
    .arg(github_post())
    .args(["pr-merge", "--claims-dir"])
    .arg(world.claims_dir())
    .args(["--evidence-dir"])
    .arg(&world.evidence)
    .arg("5046");
  let inside_run = run_in(&mut inside, world.sandbox.root());

  assert_eq!(outside_run.code, 2, "{}", outside_run.describe());
  assert_eq!(inside_run.code, 2, "{}", inside_run.describe());
  let expected = "api --hostname github.com repos/chnlich/charlie-bot/pulls/5046 --jq .draft";
  assert_eq!(gh_log_lines(&outside_log), [expected], "{}", outside_run.describe());
  assert_eq!(gh_log_lines(&world.gh_log), [expected], "{}", inside_run.describe());
}
