//! The small-output rule of the read budget: which Bash and Read outputs pass whole once the turn's budget is spent,
//! and the words the notices say about it.
//!
//! An output of at most `SMALL_OUTPUT_CHARS` characters passes whole when it does not fit the remaining budget: the
//! call already ran, and the model needs its verdict or id. It is counted, and it carries the small-output notice.
//! Small outputs pass until the counted total reaches `SMALL_OUTPUT_CEILING_CHARS`. A larger output is withheld, and
//! its withhold notice names the size that still passes.

/// The largest output that passes whole when it does not fit the remaining budget. The withhold notice is itself about
/// 1,000 characters, so withholding a shorter output saves no context, and Claude Code shows this many characters of
/// any persisted output as its preview (`PERSISTED_PREVIEW_CHARS`). A push result, a test verdict or an id fits within
/// it.
pub(super) const SMALL_OUTPUT_CHARS: usize = 2_000;

/// The counted total up to which a small output passes with the budget spent: one more budget of small outputs, so
/// twice the read budget. Small outputs are counted, so a turn of many small reads stops here.
pub(super) const SMALL_OUTPUT_CEILING_CHARS: usize = 32_000;

/// The largest output that passes whole with the budget spent, at a counted total: `SMALL_OUTPUT_CHARS`, or what the
/// ceiling leaves when that is less.
pub(super) fn small_output_room(counted: usize) -> usize {
  SMALL_OUTPUT_CHARS.min(SMALL_OUTPUT_CEILING_CHARS.saturating_sub(counted))
}

/// What a withhold notice says about the withheld output's size: why it is withheld, what part of it a rerun can
/// read, and the size that rerun must stay within. The size is the larger of the budget left and the small-output room.
/// When both are zero, `part` names no rerun: nothing counted passes.
pub(super) struct WithheldSize {
  pub(super) reason: String,
  pub(super) part: String,
  pub(super) cap: usize,
}

/// The size wording of the notice that withholds an output of `size` characters at a counted total, under a read
/// budget of `budget` characters.
pub(super) fn withheld_size(size: usize, counted: usize, budget: usize) -> WithheldSize {
  let left = budget.saturating_sub(counted);
  let cap = left.max(small_output_room(counted));
  let reason = if left > 0 {
    format!(
      "{size} characters exceed the {left} characters left in this turn's 16,000-character small-material budget \
      (Direct Work, prompts/master.md)."
    )
  } else {
    format!(
      "{size} characters, with this turn's 16,000-character small-material budget (Direct Work, prompts/master.md) \
      spent."
    )
  };
  let part = if cap == 0 {
    "No further counted output passes this turn: its material has reached the 32,000-character ceiling for small \
    outputs."
      .to_string()
  } else if cap > left {
    format!(
      "An output of at most {cap} characters still passes: to read part of it yourself, rerun the read capped within \
      {cap} characters."
    )
  } else {
    format!("To read part of it yourself, rerun the read capped within {cap} characters.")
  };
  WithheldSize { reason, part, cap }
}

/// The notice that rides a small output passed with the budget spent. `total` is the counted total with this output,
/// and `handoff` is the handoff sentence of the line, with its leading space, or the empty string.
pub(super) fn small_output_notice(total: usize, handoff: &str) -> String {
  let room = small_output_room(total);
  let next = if room > 0 {
    format!("A larger output is withheld, so cap each further read within {room} characters.")
  } else {
    "Each further counted output is withheld.".to_string()
  };
  format!(
    "This turn's 16,000-character small-material budget (Direct Work, prompts/master.md) is spent: its material totals \
    {total} characters. This output passed whole because it is within 2,000 characters; such outputs pass until the \
    total reaches 32,000 characters. {next}{handoff}"
  )
}

#[cfg(test)]
mod tests;
