//! The Bash calls whose commands bring no material: a `cd` prefix, a command whose output is discarded, and a
//! stdin-only filter of an exempt read's output (`material.rs`). A call with a second command of material stays
//! ordinary material, subject to the per-output limit.

use serde_json::json;

use super::super::exempt_class;
use super::{RunHome, bash_event, run_event};

/// The Direct Work class of a Bash command, as the hook judges it.
fn class(command: &str) -> Option<String> {
  let input = json!({"command": command}).as_object().unwrap().clone();
  exempt_class("Bash", &input, None, &[])
}

/// The two forms of the status flow that the hook once withheld: the status is shown through a filter after a `cd`,
/// and the status read's output is discarded before the set. The discarded read brings no material, so the set's
/// outcome is the call's only material: a lone write, which keeps the `write_outcome` class and stays exempt.
#[test]
fn the_status_flow_forms_are_exempt() {
  let cases = [
    (
      "cd /charliebot/sessions/s && charliebot web status show | head -n 3",
      Some("status_decision"),
    ),
    (
      "charliebot web status show > /dev/null && charliebot web status set --file tmp/status_1418.json",
      Some("write_outcome"),
    ),
  ];
  for (command, expected) in cases {
    assert_eq!(class(command).as_deref(), expected, "{command}");
  }
}

/// A `cd` prefix, a discarded output and a stdin-only filter bring no material: the read beside them keeps its class.
#[test]
fn decorations_that_bring_no_material_keep_the_class_of_the_read() {
  let cases = [
    ("cd /s && charliebot session conclusion --session s", Some("child_conclusion")),
    ("cd /s && charliebot session dialog --from user", Some("user_words")),
    ("cd /s && charliebot taste query --domain app", Some("status_decision")),
    ("cd /s && charliebot web reply --file x", Some("write_outcome")),
    ("cd /repo && cat CLAUDE.md", Some("rule_skill")),
    ("cd /s/artifacts && cat plan_x.html", Some("approval_object")),
    ("charliebot web status show | head -n 3 | grep -n x", Some("status_decision")),
    ("charliebot web status show | head -n 3 > tmp/out.txt", Some("status_decision")),
    ("charliebot session dialog --from user | tail -n 5", Some("user_words")),
    ("charliebot session conclusion --session s | head -c 3000 | wc -c", Some("child_conclusion")),
    ("cat big.txt > /dev/null && charliebot web status show", Some("status_decision")),
    (
      "charliebot web status show > /dev/null 2>&1; charliebot web status show",
      Some("status_decision"),
    ),
  ];
  for (command, expected) in cases {
    assert_eq!(class(command).as_deref(), expected, "{command}");
  }
}

/// A `cd` prefix on a path-matched read keeps its class: the session memo, read from the manager turn's own directory,
/// and a child's report.
#[test]
fn a_cd_prefix_keeps_the_class_of_a_path_read() {
  let session = "/charliebot/sessions/s";
  let cases = [
    (format!("cd {session} && cat memo.md"), "session_memo"),
    ("cd /charliebot/sessions/s/data/runs/r && cat report.md".to_string(), "child_conclusion"),
  ];
  for (command, expected) in cases {
    let input = json!({"command": command}).as_object().unwrap().clone();
    assert_eq!(
      exempt_class("Bash", &input, Some(session), &[]).as_deref(),
      Some(expected),
      "{command}"
    );
  }
}

/// A second command with material, a file operand of a filter, or a write's output that the call shows keeps the call
/// ordinary material. A quoted `> hi` is an argument, not a redirect that would discard the write's output.
#[test]
fn a_second_material_command_keeps_the_call_ordinary() {
  let cases = [
    "charliebot web status show | grep x somefile",
    "charliebot web status show && cat somefile",
    "charliebot web status show & cat somefile",
    "charliebot web status show | head -n 3 somefile",
    "charliebot web status show | grep -r x",
    "charliebot web status show | head -n 3 | sed -n 1p",
    "charliebot session conclusion --session s | cat somefile",
    "charliebot web reply --file x | tail -3",
    "charliebot web reply --file x 2>&1 >/dev/null && charliebot web status show",
    "charliebot web reply --file x > /dev/null && cat somefile",
    "charliebot web reply --message \"> hi\" && charliebot web status show",
  ];
  for command in cases {
    assert_eq!(class(command), None, "{command}");
  }
}

/// The status flow passes whole at any size: its output is the status the agent asked for, which the per-output limit
/// does not withhold.
#[test]
fn the_status_flow_forms_pass_whole_at_any_size() {
  let home = RunHome::new();
  for command in [
    "cd /charliebot/sessions/s && charliebot web status show | head -n 3",
    "charliebot web status show > /dev/null && charliebot web status set --file tmp/status_1418.json",
  ] {
    let (result, output) = run_event(&home, &bash_event(command, "s".repeat(20_000)));
    result.unwrap();
    assert!(output.is_empty(), "{command}");
  }
  assert!(home.state().withheld.is_empty());
}
