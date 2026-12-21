//! The precedent-delegation contract: its rule in `prompts/master.md` (Action Boundaries) and the two pointers to it in
//! `skills/plan-approval/SKILL.md` and `prompts/web_reply.md`. It also pins the `## External System Writes` draft gates:
//! a new pull request opens directly with `gh`, while the other user-name writes keep the draft click.
//!
//! Each test checks the words that carry an invariant. Whitespace is collapsed first, so a re-wrapped line never fails
//! a test, and no test pins a whole paragraph.

use std::fs;
use std::path::PathBuf;

/// Collapses every run of whitespace to one space, so a line break in the source never splits a phrase.
fn squeeze(text: &str) -> String {
  text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn repo_file(relative: &str) -> String {
  let root =
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).ancestors().nth(4).expect("repo root").to_path_buf();
  fs::read_to_string(root.join(relative)).unwrap_or_else(|error| panic!("read {relative}: {error}"))
}

/// The section under the level-two `heading` of `text`, from its heading to the next level-two heading.
fn section(text: &str, heading: &str) -> String {
  let marker = format!("\n{heading}\n");
  let start = text.find(&marker).unwrap_or_else(|| panic!("no `{heading}` section")) + marker.len();
  let end = text[start..].find("\n## ").map_or(text.len(), |offset| start + offset);
  text[start..end].to_string()
}

/// The `## Action Boundaries` section of `prompts/master.md`.
fn action_boundaries_section() -> String {
  section(&repo_file("prompts/master.md"), "## Action Boundaries")
}

/// The bullet whose first line starts with `lead`: that line and the indented lines that continue it, squeezed.
fn bullet(text: &str, lead: &str) -> String {
  let mut lines = text.lines().skip_while(|line| !line.starts_with(lead));
  let first = lines.next().unwrap_or_else(|| panic!("no bullet starts with `{lead}`"));
  let mut body = vec![first];
  body.extend(lines.take_while(|line| line.starts_with("  ")));
  squeeze(&body.join(" "))
}

fn assert_carries(text: &str, phrases: &[&str], place: &str) {
  for phrase in phrases {
    assert!(text.contains(phrase), "{place} lacks the invariant `{phrase}`");
  }
}

#[test]
fn action_boundaries_settles_a_reversible_question_by_its_matching_rows_and_earlier_answers() {
  let section = squeeze(&action_boundaries_section());
  assert_carries(
    &section,
    &[
      "When a question is reversible",
      "at least one matching row or earlier answer exists",
      "every matching row and earlier answer points to one option",
      "settle the question directly by that option",
    ],
    "Action Boundaries",
  );
}

#[test]
fn action_boundaries_defines_a_row_and_an_earlier_answer_as_matching_a_question() {
  let section = squeeze(&action_boundaries_section());
  assert_carries(
    &section,
    &[
      "An active row in the taste store matches a question when the row's situation contains the step that the question decides",
      "An earlier answer matches a question when the user answered the same step on an earlier page of the line",
      "in a resolved item marked `data-approver-answer` whose approver is the user",
    ],
    "Action Boundaries",
  );
}

#[test]
fn action_boundaries_records_an_earlier_answer_and_keeps_a_parent_approved_user_question_open() {
  let section = squeeze(&action_boundaries_section());
  assert_carries(
    &section,
    &[
      "When a page holds a question that an earlier answer settles, record it as the user's answer",
      "When a parent node approves a page, an uncovered question that only the user makes stays open until the user answers it",
    ],
    "Action Boundaries",
  );
}

#[test]
fn session_history_answers_a_question_about_past_work_from_the_precedents_before_the_code() {
  let history = squeeze(&section(&repo_file("prompts/master.md"), "## Session History"));
  assert_carries(
    &history,
    &[
      "When the user asks how something was done before, answer first from the matching active taste rows and the earlier answers on the pages of this session and its parent sessions",
      "Then read the code. Name each place where the code departs from them.",
    ],
    "the Session History section",
  );
}

#[test]
fn a_should_not_be_a_question_row_falls_back_to_a_reversible_option_that_does_not_wait() {
  let section = squeeze(&action_boundaries_section());
  assert_carries(
    &section,
    &[
      "a pick entry whose answer starts with `This should not be a question`",
      "its option waits for the user",
      "choose a reversible option that does not wait for the user if one exists",
    ],
    "Action Boundaries",
  );
}

#[test]
fn the_settled_choice_names_its_t_id_in_the_reply_or_report() {
  let section = squeeze(&action_boundaries_section());
  assert_carries(
    &section,
    &[
      "State the chosen option and each matching `T<id>` with its gloss (Naming) or the earlier answer",
      "in one concise line in the reader's own everyday words",
      "and not a fixed reply phrase",
      "in the settled block (`details#settled`",
      "otherwise in the session reply or report",
    ],
    "Action Boundaries",
  );
}

/// The keep-with-user list holds three kinds, and each kind keeps its key words in the list.
#[test]
fn the_keep_with_the_user_list_holds_its_three_kinds() {
  let section = action_boundaries_section();
  let lines: Vec<&str> = section.lines().collect();
  let intro = lines
    .iter()
    .position(|line| line.starts_with("When any of these holds, keep the question with the user:"))
    .expect("the keep-with-the-user list has its introducing line");
  let mut items: Vec<String> = Vec::new();
  let body_lines = lines[intro + 1..].iter().take_while(|line| !line.trim().is_empty());
  for line in body_lines {
    if let Some(text) = line.strip_prefix("- ") {
      items.push(text.to_string());
    } else if let Some(item) = items.last_mut() {
      item.push(' ');
      item.push_str(line.trim());
    }
  }
  assert_eq!(items.len(), 3, "the list keeps three kinds, found: {items:#?}");
  let kinds: [&[&str]; 3] = [
    &[
      "high-consequence step above",
      "resident memory assigns to the user",
      "explicit approval that a rule requires",
    ],
    &["only the user has", "the review of a delivered product", "Waiting on you"],
    &[
      "matching active rows or earlier answers disagree",
      "the recommended option departs from a matching row or earlier answer",
      "no reversible non-waiting option exists for a `This should not be a question` entry",
      "a matching row outside such an entry chose to wait for the user",
    ],
  ];
  let items_with_kinds = items.iter().zip(kinds);
  for (item, phrases) in items_with_kinds {
    assert_carries(item, phrases, "the keep-with-the-user list");
  }
}

#[test]
fn the_plan_approval_dont_guess_bullet_defers_to_action_boundaries_and_never_picks_silently() {
  let skill = repo_file("skills/plan-approval/SKILL.md");
  assert_carries(
    &bullet(&skill, "- Don't guess:"),
    &[
      "numbered divergence",
      "When an active row settles a point under Action Boundaries in `prompts/master.md`",
      "write that point as one line of the page's settled block (`details#settled`",
      "never silently pick a reading",
    ],
    "the Don't guess bullet of skills/plan-approval/SKILL.md",
  );
}

#[test]
fn the_plan_approval_established_practice_bullet_yields_to_a_settling_row() {
  let skill = repo_file("skills/plan-approval/SKILL.md");
  assert_carries(
    &bullet(&skill, "- When established practice answers a choice"),
    &[
      "an active row in the taste store settles the choice under Action Boundaries in `prompts/master.md`",
      "disagrees with established practice",
      "follow that row",
      "name the departed practice in the reply",
    ],
    "the established practice bullet of skills/plan-approval/SKILL.md",
  );
}

#[test]
fn the_web_reply_points_to_action_boundaries_and_names_the_t_id() {
  let reply = repo_file("prompts/web_reply.md");
  assert_carries(
    &bullet(&reply, "- When a plan trade-off is a reversible design choice"),
    &["an active row settles a reversible question under Action Boundaries in `prompts/master.md`"],
    "the trade-off bullet of prompts/web_reply.md",
  );
  assert_carries(
    &bullet(&reply, "- When the reply links a page whose settled block holds a choice"),
    &[
      "`#settled` on the page URL",
      "the matching `T<id>` with its gloss (Naming in `prompts/master.md`) when a precedent applies",
      "in the reader's own everyday words",
    ],
    "the settled-block bullet of prompts/web_reply.md",
  );
}

/// Each site that names a precedent points at the gloss that the Naming section defines, rather than restating it.
#[test]
fn the_precedent_sites_point_to_the_naming_gloss() {
  let sites = [
    ("prompts/master.md (Action Boundaries)", squeeze(&action_boundaries_section())),
    ("prompts/web_reply.md", squeeze(&repo_file("prompts/web_reply.md"))),
    ("prompts/plan_template.html", squeeze(&repo_file("prompts/plan_template.html"))),
    (
      "rust/crates/features/taste/src/store.rs",
      squeeze(&repo_file("rust/crates/features/taste/src/store.rs")),
    ),
  ];
  for (place, text) in sites {
    assert!(text.contains("gloss (Naming"), "{place} does not point to the Naming gloss");
  }
}

/// Naming defines the three shorthand kinds once, as a vertical list. `prompts/cold_read.md` keeps no copy of the list.
#[test]
fn the_three_shorthand_kinds_are_defined_once_in_naming() {
  let naming = squeeze(&section(&repo_file("prompts/master.md"), "## Naming"));
  assert_carries(
    &naming,
    &["a taste row id, `T<id>`;", "a label that a task coins", "an internal codename."],
    "the Naming section",
  );
  let cold_read = repo_file("prompts/cold_read.md");
  for kind in ["a taste row id", "a label that a task coins", "an internal codename"] {
    assert!(!cold_read.contains(kind), "prompts/cold_read.md restates the shorthand kind `{kind}`");
  }
}

/// The contract has one home. The two pointers name Action Boundaries and do not restate the rule.
#[test]
fn the_pointers_do_not_restate_the_contract() {
  for file in ["skills/plan-approval/SKILL.md", "prompts/web_reply.md"] {
    let text = squeeze(&repo_file(file));
    for phrase in ["clearly matches its situation", "settle the question directly by that option"] {
      assert!(
        !text.contains(phrase),
        "{file} restates the contract: `{phrase}` belongs only in prompts/master.md"
      );
    }
  }
}

/// A new pull request opens directly with `gh` and carries neither prefix; the draft click still gates a
/// colleague-opening message and the other user-name writes.
#[test]
fn external_system_writes_opens_new_pull_requests_with_gh_and_keeps_the_click_gates() {
  let section = squeeze(&section(&repo_file("prompts/master.md"), "## External System Writes"));
  assert_carries(
    &section,
    &[
      "A Slack message, or a GitHub comment, in the user's name",
      "is registered with `charliebot slack draft` or `charliebot github draft`",
      "A new pull request's body carries neither prefix",
      "opens directly with `gh` without waiting for a draft-card click",
      "A message that starts a conversation with a colleague still waits for the click",
      "Other such writes wait for the full draft and take off",
    ],
    "External System Writes",
  );
  assert!(
    !section.contains("and a new pull request, still wait for the click"),
    "External System Writes still has a new pull request wait for the click"
  );
}
