use serde_json::json;

use super::super::tests::{RunHome, bash_event, decision_of, read_event, run_event};
use super::super::{BUDGET_CHARS, lead_handoff, withhold_notice};
use super::{SMALL_OUTPUT_CEILING_CHARS, SMALL_OUTPUT_CHARS, small_output_notice};

/// The withheld notice of an output of `size` characters at a counted total, on a line with no handoff.
fn withhold_text(size: usize, counted: usize) -> String {
  withhold_notice(size, counted, false, false)
}

/// The small-output notice at a counted total that includes the passed output, on a line with no handoff.
fn small_text(total: usize) -> String {
  small_output_notice(total, "")
}

/// A small output passes whole with the budget spent: the call already ran, and the model needs its verdict. It is
/// counted, and the notice rides it as additional context.
#[test]
fn a_small_bash_output_passes_whole_and_counts_with_the_budget_spent() {
  for (seeded, size) in [(20_000, 500), (BUDGET_CHARS, SMALL_OUTPUT_CHARS), (15_900, 101)] {
    let home = RunHome::new();
    home.seed_counted(seeded);
    let (result, output) = run_event(&home, &bash_event("git push", "x".repeat(size)));
    result.unwrap();
    let decision = decision_of(&output);
    assert!(decision["hookSpecificOutput"].get("updatedToolOutput").is_none(), "{seeded} + {size}");
    assert_eq!(decision["hookSpecificOutput"]["hookEventName"], json!("PostToolUse"));
    assert_eq!(decision["hookSpecificOutput"]["additionalContext"].as_str().unwrap(), small_text(seeded + size));
    let state = home.state();
    assert_eq!(state.counted, seeded + size);
    assert!(state.withheld.is_empty());
    assert_eq!(state.notices, 1);
  }
}

#[test]
fn a_small_read_passes_whole_and_counts_with_the_budget_spent() {
  let home = RunHome::new();
  home.seed_counted(BUDGET_CHARS);
  let (result, output) = run_event(&home, &read_event("/repo/notes/id.txt", &"y".repeat(300)));
  result.unwrap();
  let decision = decision_of(&output);
  assert!(decision["hookSpecificOutput"].get("updatedToolOutput").is_none());
  assert_eq!(decision["hookSpecificOutput"]["additionalContext"].as_str().unwrap(), small_text(BUDGET_CHARS + 300));
  assert_eq!(home.state().counted, BUDGET_CHARS + 300);
}

/// One character past the small size is withheld with the budget spent, and the notice names a size that passes.
#[test]
fn an_output_past_the_small_size_is_withheld_with_the_budget_spent() {
  let home = RunHome::new();
  home.seed_counted(20_000);
  let size = SMALL_OUTPUT_CHARS + 1;
  let (result, output) = run_event(&home, &bash_event("cat big.txt", "x".repeat(size)));
  result.unwrap();
  let decision = decision_of(&output);
  let replaced = decision["hookSpecificOutput"]["updatedToolOutput"]["stdout"].as_str().unwrap();
  assert_eq!(replaced, withhold_text(size, 20_000));
  assert!(replaced.starts_with(
    "Output withheld: 2001 characters, with this turn's 16,000-character small-material budget (Direct Work, \
    prompts/master.md) spent. The call already ran; only its output is withheld. An output of at most 2000 \
    characters still passes: to read part of it yourself, rerun the read capped within 2000 characters. "
  ));
  assert!(!replaced.contains("within 0 characters"));
  assert_eq!(home.state().counted, 20_000);
  assert_eq!(home.state().withheld[0].chars, size);
}

/// Small outputs are counted, so they stop passing at the ceiling: the last one that passes ends on it, the room
/// shrinks to what the ceiling leaves, and past it a small output is withheld by a notice that names no rerun.
#[test]
fn small_outputs_pass_up_to_the_ceiling_and_are_withheld_past_it() {
  let home = RunHome::new();
  home.seed_counted(SMALL_OUTPUT_CEILING_CHARS - 600);
  let (result, output) = run_event(&home, &bash_event("first", "x".repeat(601)));
  result.unwrap();
  let replaced =
    decision_of(&output)["hookSpecificOutput"]["updatedToolOutput"]["stdout"].as_str().unwrap().to_string();
  assert!(replaced.contains("An output of at most 600 characters still passes"), "{replaced}");

  let (result, output) = run_event(&home, &bash_event("second", "x".repeat(600)));
  result.unwrap();
  let notice = decision_of(&output)["hookSpecificOutput"]["additionalContext"].as_str().unwrap().to_string();
  assert!(notice.ends_with("Each further counted output is withheld."), "{notice}");
  assert_eq!(home.state().counted, SMALL_OUTPUT_CEILING_CHARS);

  let (result, output) = run_event(&home, &bash_event("third", "x"));
  result.unwrap();
  let replaced =
    decision_of(&output)["hookSpecificOutput"]["updatedToolOutput"]["stdout"].as_str().unwrap().to_string();
  assert_eq!(replaced, withhold_text(1, SMALL_OUTPUT_CEILING_CHARS));
  assert!(replaced.starts_with(
    "Output withheld: 1 characters, with this turn's 16,000-character small-material budget (Direct Work, \
    prompts/master.md) spent. The call already ran; only its output is withheld. No further counted output passes \
    this turn: its material has reached the 32,000-character ceiling for small outputs. The runtime refuses a \
    worker handoff on this line, so decide from the material already in this turn and the uncounted reads below.\n"
  ));
  assert!(!replaced.contains("rerun"));
  assert_eq!(home.state().counted, SMALL_OUTPUT_CEILING_CHARS);
  assert_eq!(home.state().withheld.len(), 2);
}

/// The numbers the notices spell out are the constants.
#[test]
fn the_notices_spell_the_constants() {
  assert_eq!((BUDGET_CHARS, SMALL_OUTPUT_CHARS, SMALL_OUTPUT_CEILING_CHARS), (16_000, 2_000, 32_000));
  assert_eq!(SMALL_OUTPUT_CEILING_CHARS, 2 * BUDGET_CHARS);
  let notice = small_output_notice(16_500, lead_handoff(true, true));
  assert_eq!(
    notice,
    "This turn's 16,000-character small-material budget (Direct Work, prompts/master.md) is spent: its material \
    totals 16500 characters. This output passed whole because it is within 2,000 characters; such outputs pass \
    until the total reaches 32,000 characters. A larger output is withheld, so cap each further read within 2000 \
    characters. When you act as a lead, hand each further read of large material to a subagent (the `Agent` tool) \
    or to a repo-less worker with `--task-type script-run`."
  );
}
