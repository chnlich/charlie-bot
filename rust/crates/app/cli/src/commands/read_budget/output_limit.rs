//! The per-output limit of the read-budget hook: a successful Bash or Read output longer than `OUTPUT_LIMIT_CHARS`
//! characters is withheld, and the notice that replaces it names the size, the limit and the routes to the content.

/// The largest successful Bash or Read output, in characters, that the model reads whole (Direct Work,
/// `prompts/master.md`). A larger output is withheld wherever it falls in the turn.
pub(super) const OUTPUT_LIMIT_CHARS: usize = 12_000;

/// The notice that replaces a withheld output of `size` characters. It states the size, the limit for one output, that
/// the call already ran, and how to reach the content: a rerun in parts within the limit, or a handoff through the
/// routes the turn has. It lists the reads the hook never withholds.
pub(super) fn withhold_notice(size: usize, agent_tool: bool, can_delegate: bool) -> String {
  let handoff = match (agent_tool, can_delegate) {
    (true, true) => {
      "To read all of it, hand the read to a subagent (the `Agent` tool) or to a repo-less worker with `--task-type script-run`."
    }
    (true, false) => "To read all of it, hand the read to a subagent (the `Agent` tool).",
    (false, true) => {
      "To read all of it, hand the read to a repo-less worker with `--task-type script-run`."
    }
    (false, false) => {
      "The runtime refuses a worker handoff on this line, so read large material in parts."
    }
  };
  format!(
    "Output withheld: {size} characters, over the {OUTPUT_LIMIT_CHARS}-character limit for one Bash or Read output. \
    The call already ran; only its output is withheld. To read part of it yourself, rerun the read in parts of at \
    most {OUTPUT_LIMIT_CHARS} characters. {handoff}\n\
    The runtime does not withhold these reads of decision material:\n\
    - a child's conclusion, through `charliebot session conclusion --session <child id>`;\n\
    - the user's words, through `charliebot session dialog --from user`;\n\
    - your session memo, `memo.md` in the session directory;\n\
    - a plan or understanding page through its file under artifacts/, and a rule or skill file read whole.\n\
    The runtime does not withhold the output of a CharlieBot write command that is the only command of its call, such \
    as `charliebot web reply --file <file>`."
  )
}

#[cfg(test)]
mod tests;
