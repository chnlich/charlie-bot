//! The key of each shape of failed result.

use super::message_key;

fn output_key(output: &str) -> Option<String> {
  message_key(&format!("Exit code 1\n{output}"), true)
}

#[test]
fn a_failure_report_outranks_the_lines_before_it() {
  let welcome =
    "正在启动你的登录环境，请稍候。\ntool: the service answered 400: a field applies to GPU jobs";
  assert_eq!(
    output_key(welcome).unwrap(),
    "Exit code 1: tool: the service answered <n>: a field applies to GPU jobs"
  );
  let check = "wrote /data/synthetic/page.html\nok head\nFAIL labels: a statement has no label";
  assert_eq!(output_key(check).unwrap(), "Exit code 1: FAIL labels: a statement has no label");
  let help =
    "convert Write a draft, and the report to standard error\nerror: unrecognized subcommand 'x'";
  assert_eq!(output_key(help).unwrap(), "Exit code 1: error: unrecognized subcommand 'x'");
}

#[test]
fn output_without_a_report_groups_by_a_failure_word() {
  let timeout = "Command timed out after 2m 0s\nstill building";
  assert_eq!(output_key(timeout).unwrap(), "Exit code 1: Command timed out after 2m <n>s");
}

#[test]
fn output_that_names_no_failure_groups_by_its_exit_code() {
  assert_eq!(output_key("394 total").unwrap(), "Exit code 1: the output names no failure");
  // `wc` says it could not read a directory; that line names no failure.
  assert_eq!(
    output_key("wc: env: Is a directory\n      394 total").unwrap(),
    "Exit code 1: the output names no failure"
  );
  // Output with no worded line still has no key.
  assert_eq!(output_key("123\n---"), None);
}

#[test]
fn a_closing_line_that_states_a_failure_is_the_cause() {
  for line in [
    "python3: can't open file '/a/b': [Errno 20] Not a directory",
    "/bin/bash: line 3: cd: /a/b: Not a directory",
    "comm: input is not in sorted order",
    "CONFLICT (content): Merge conflict in a.py",
  ] {
    let key = output_key(&format!("still building\n{line}")).unwrap();
    assert!(!key.ends_with("the output names no failure"), "{key}");
  }
  // A program's progress line states no failure.
  assert_eq!(
    output_key("tool: wait: run abc is RUNNING").unwrap(),
    "Exit code 1: the output names no failure"
  );
  let deadline =
    "still building\ncharliebot foreground deadline: command ended at the 895 s limit (exit 143).";
  assert_eq!(
    output_key(deadline).unwrap(),
    "Exit code 1: charliebot foreground deadline: command ended at the <n>s limit (exit <n>)."
  );
  let cut = "This command was cut off: it was killed while Claude Code was shutting down.";
  assert_eq!(output_key(cut).unwrap(), format!("Exit code 1: {cut}"));
}

#[test]
fn a_result_without_an_exit_line_keeps_its_last_worded_line() {
  let text = "The tool use was rejected\nSTOP and wait\n---";
  assert_eq!(message_key(text, true).unwrap(), "STOP and wait");
}

#[test]
fn pending_gh_pr_checks_group_under_exit_8() {
  let table = "frontend-test\tpending\t0\thttps://github.com/o/r/actions/runs/1/job/2\ncontract-check\tpass\t3s\thttps://github.com/o/r/actions/runs/2/job/3";
  assert_eq!(
    message_key(&format!("Exit code 8\n{table}"), true).unwrap(),
    "Exit code 8: gh pr checks: checks are pending"
  );
  // Whatever else the call printed does not matter: a script's comment is not the cause.
  let noisy = format!(
    "Exit code 8\n# does not exit 0, or width-check.sh finds a too-wide comment line or cannot\n{table}"
  );
  assert_eq!(message_key(&noisy, true).unwrap(), "Exit code 8: gh pr checks: checks are pending");
  // Pending rows under another exit code are no verdict: `gh` exits 8 only while checks pend.
  assert_eq!(
    message_key(&format!("Exit code 1\n{table}"), true).unwrap(),
    "Exit code 1: the output names no failure"
  );
}

#[test]
fn a_failed_gh_pr_checks_row_names_a_failed_check() {
  let table = "rust-test\tfail\t2m\thttps://github.com/o/r/actions/runs/1/job/2\nfrontend-test\tpending\t0\thttps://github.com/o/r/actions/runs/1/job/3";
  assert_eq!(
    message_key(&format!("Exit code 1\n{table}"), true).unwrap(),
    "Exit code 1: gh pr checks: a check failed"
  );
  // `gh` exits 8 only while no check failed, so under exit 8 the pending rows are the verdict.
  assert_eq!(
    message_key(&format!("Exit code 8\n{table}"), true).unwrap(),
    "Exit code 8: gh pr checks: checks are pending"
  );
}

#[test]
fn devin_results_group_like_exit_code_results() {
  let report = "ls: cannot access 'b': No such file or directory";
  assert_eq!(
    message_key(&format!("Exited with code 2\n{report}"), true),
    message_key(&format!("Exit code 2\n{report}"), true)
  );
  assert_eq!(message_key("Exited with code 2", true), None);
  assert_eq!(
    message_key(&format!("/data/synthetic/bin/python\n{report}"), true),
    message_key(report, true)
  );
}

#[test]
fn a_refusal_and_a_tool_error_keep_their_first_line() {
  let refusal = "Tool rejected: This command is refused. Run it as:\n  error: not this line";
  assert_eq!(message_key(refusal, true).unwrap(), "This command is refused. Run it as:");
  assert_eq!(
    message_key("The edit was rejected\nerror: detail", false).unwrap(),
    "The edit was rejected"
  );
}
