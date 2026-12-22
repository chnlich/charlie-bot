//! The server's check of a delegate request's `## Test Conditions` section: a section that is present is checked
//! for its form, and a bound task's prompt is not read as a spec.

use super::*;

#[test]
fn a_test_conditions_section_is_checked_for_its_form_and_a_bound_task_is_not() {
  let script_run = |description: &str| {
    parse_delegate_request(Some(json!({
      "session_id": "synthetic-session",
      "description": description,
      "task_type": "script-run",
      "keep_worktree": false,
    })))
    .map_err(|_| "the request body is refused")
    .expect("the body parses")
  };
  let malformed = script_run("## Goal\n\nRun.\n\n## Test Conditions\n\n- timeout of 30 seconds\n");
  let detail = delegate_field_contract(&malformed).expect_err("a malformed line is refused");
  assert!(detail.contains("line 7"), "{detail}");
  delegate_field_contract(&script_run("## Goal\n\nRun.\n"))
    .expect("a spec without the section is accepted");
  delegate_field_contract(&script_run("## Test Conditions\n\n- (none)\n"))
    .expect("none is accepted");
  let bound = parse_delegate_request(Some(json!({
    "session_id": "synthetic-session",
    "description": "## Test Conditions\n\n- timeout of 30 seconds\n",
    "bound_task": "synthetic-cron-task",
  })))
  .map_err(|_| "the bound body is refused")
  .expect("the bound body parses");
  delegate_field_contract(&bound).expect("a bound task's prompt is not a delegation spec");
}
