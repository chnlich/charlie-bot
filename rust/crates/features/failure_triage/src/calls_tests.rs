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
fn output_without_a_report_groups_by_a_failure_word_else_its_last_worded_line() {
  let timeout = "Command timed out after 2m 0s\nstill building";
  assert_eq!(output_key(timeout).unwrap(), "Exit code 1: Command timed out after 2m <n>s");
  assert_eq!(output_key("0123abc4567\nnot ancestor\n---").unwrap(), "Exit code 1: not ancestor");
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
