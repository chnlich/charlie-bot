use charliebot_agents::foreground::call_command;
use serde_json::json;

use super::super::tests::{RunHome, bash_event, run_event};
use super::super::{BUDGET_CHARS, exempt_class};
use super::judged_input;

/// The Direct Work class of a Bash command as the hook judges it: a call line is decoded first.
fn exemption(command: &str) -> Option<String> {
  let input = json!({"command": command}).as_object().unwrap().clone();
  let judged = judged_input("Bash", &input).unwrap();
  exempt_class("Bash", &judged, None, &[])
}

/// The foreground cap rewrites a Bash command into its call line before the hook reads it. A lone CharlieBot write
/// and a lone `web status show` pass whole in that rewritten form, as they do in the original form.
#[test]
fn a_lone_charliebot_write_or_status_read_passes_whole_in_both_forms() {
  let home = RunHome::new();
  home.seed_counted(BUDGET_CHARS);
  for command in
    ["charliebot web reply --file x.md", "charliebot web status set --file x.json", "charliebot web status show"]
  {
    for written in [command.to_string(), call_command(command)] {
      let (result, output) = run_event(&home, &bash_event(written.clone(), "r".repeat(5_000)));
      result.unwrap();
      assert!(output.is_empty(), "{written}");
    }
  }
  assert_eq!(home.state().counted, BUDGET_CHARS);
  assert!(home.state().withheld.is_empty());
}

/// A compound that names a CharlieBot write counts and fails the hook with exit 2 in the rewritten form, as in the
/// original form: the call line decodes to the whole compound, which is judged as one command, and a withheld write
/// receipt never leaves the call looking like an exit-0 success.
#[test]
fn a_compound_with_a_charliebot_write_counts_in_the_rewritten_form() {
  let home = RunHome::new();
  home.seed_counted(BUDGET_CHARS);
  let compounds =
    ["cat a && charliebot web status set --file x.json", "charliebot web status set --file x.json; cat big.txt"];
  for command in compounds {
    let (result, output) = run_event(&home, &bash_event(call_command(command), "b".repeat(3_000)));
    let error = result.expect_err("a withheld MixedWrite fails the hook");
    assert_eq!(error.code, 2, "{command}");
    assert!(error.body["error"].as_str().unwrap().contains("write's receipt"), "{command}: {error:?}");
    assert!(output.is_empty(), "{command}");
  }
  assert_eq!(home.state().counted, BUDGET_CHARS);
  assert_eq!(home.state().withheld.len(), compounds.len());
}

/// Each exemption class that the original form takes also holds for its rewritten call line, and a compound keeps the
/// class that it lacks in the original form. A call line that is one segment of a compound is not decoded.
#[test]
fn each_exemption_class_holds_on_the_rewritten_form() {
  let cases: Vec<(&str, Option<&str>)> = vec![
    ("charliebot web reply --file x", Some("write_outcome")),
    ("charliebot web status show", Some("status_decision")),
    ("charliebot session dialog --from user", Some("user_words")),
    ("charliebot session conclusion --session s", Some("child_conclusion")),
    ("cat prompts/master.md", Some("rule_skill")),
    ("charliebot web status set --file x; cat big.txt", None),
    ("cat a && charliebot web status set --file x.json", None),
    ("charliebot session tree --root s | head -5", Some("status_decision")),
    ("cd /s && charliebot web status show | head -n 3", Some("status_decision")),
    (
      "charliebot web status show > /dev/null && charliebot web status set --file tmp/status.json",
      Some("write_outcome"),
    ),
    ("charliebot session conclusion --session s | head -c 3000", Some("child_conclusion")),
    ("charliebot web status show | grep x somefile", None),
    ("charliebot web status show && cat somefile", None),
  ];
  for (command, expected) in cases {
    for written in [command.to_string(), call_command(command)] {
      assert_eq!(exemption(&written).as_deref(), expected, "{command}");
    }
  }
  let call_then_read = format!("{} && cat big.txt", call_command("charliebot web reply --file x"));
  assert_eq!(exemption(&call_then_read), None);
}

/// The status flow at a spent budget passes whole in the rewritten form too: the call line decodes to the command, and
/// the decorated command keeps its exemption.
#[test]
fn the_status_flow_forms_pass_whole_on_the_rewritten_form_at_a_spent_budget() {
  let home = RunHome::new();
  home.seed_counted(BUDGET_CHARS);
  for command in [
    "cd /charliebot/sessions/s && charliebot web status show | head -n 3",
    "charliebot web status show > /dev/null && charliebot web status set --file tmp/status_1418.json",
  ] {
    let (result, output) = run_event(&home, &bash_event(call_command(command), "s".repeat(5_000)));
    result.unwrap();
    assert!(output.is_empty(), "{command}");
  }
  assert_eq!(home.state().counted, BUDGET_CHARS);
  assert!(home.state().withheld.is_empty());
}
