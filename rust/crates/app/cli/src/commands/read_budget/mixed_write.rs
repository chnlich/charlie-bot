//! The MixedWrite rule of the budget hook. A Bash call that chains a CharlieBot write verb with other commands carries the
//! write's own receipt in its output. When the per-output limit would withhold that output, the hook fails the call
//! instead: the write already ran, and an exit-0 success over a withheld receipt would hide it. The read-back verbs that
//! confirm the write are exempt, so checking the write's effect is never withheld.

use charliebot_cli_common::exit::CliExit;
use charliebot_core::event_types::SHELL_TOOL;

use super::output_limit::OUTPUT_LIMIT_CHARS;

/// Whether a PostToolUse call is a MixedWrite: a successful Bash call whose `command` chains a write verb with another
/// command. `is_mixed_command` answers that for a command, and the caller supplies it.
pub(super) fn is_mixed_write(
  succeeded: bool,
  tool_name: &str,
  command: Option<&str>,
  is_mixed_command: impl Fn(&str) -> bool,
) -> bool {
  succeeded && tool_name == SHELL_TOOL && command.is_some_and(is_mixed_command)
}

/// The failure a withheld MixedWrite reports through the hook's exit 2, with the handoff sentence of the caller's
/// line. Only a standalone write verb prints the server's receipt, which the withheld output would have hidden.
pub(super) fn withheld_failure(handoff: &str) -> CliExit {
  CliExit::usage(format!(
    "Output withheld: this Bash call chains a CharlieBot write verb with other commands, and its output is over the \
    {OUTPUT_LIMIT_CHARS}-character limit for one output, so the runtime failed the call rather than hide the write's \
    receipt behind an exit-0 success. The call already ran; its write took effect. Confirm its effect with the matching \
    exempt read — `charliebot web status`, `charliebot session dialog`, or `charliebot session tree` — and run each write \
    verb as its own command so its receipt always prints.{handoff}"
  ))
}
