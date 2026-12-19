//! A Bash call that chains a CharlieBot write verb with a read: the call is counted, and a withheld output fails the
//! hook rather than hiding the write's receipt behind an exit-0 success. A standalone write verb is not counted.

use super::super::BUDGET_CHARS;
use super::{RunHome, bash_event, run_event};

/// A write that shares its call with a read is counted, and a large output of it fails the hook with exit 2 rather
/// than withhold the write's receipt behind an exit-0 success.
#[test]
fn a_charliebot_write_chained_with_a_read_is_counted_and_never_silently_withheld() {
  let home = RunHome::new();
  home.seed_counted(BUDGET_CHARS);
  let command = "charliebot web status set --file x; cat big.txt";
  let (result, output) = run_event(&home, &bash_event(command, "b".repeat(3_000)));
  let error = result.expect_err("a withheld MixedWrite fails the hook");
  assert_eq!(error.code, 2);
  assert!(error.body["error"].as_str().unwrap().contains("write's receipt"), "{error:?}");
  assert!(output.is_empty(), "no decision JSON: the failure is the hook's exit 2");
  assert_eq!(home.state().counted, BUDGET_CHARS);
  assert_eq!(home.state().withheld.len(), 1);
}

/// The same chained call passes whole while its output fits the budget: only a withheld receipt fails the hook.
#[test]
fn a_charliebot_write_chained_with_a_read_passes_while_its_output_fits() {
  let home = RunHome::new();
  let command = "charliebot web status set --file x; cat small.txt";
  let (result, output) = run_event(&home, &bash_event(command, "s".repeat(100)));
  result.unwrap();
  assert!(output.is_empty());
  assert_eq!(home.state().counted, 100);
  assert!(home.state().withheld.is_empty());
}
