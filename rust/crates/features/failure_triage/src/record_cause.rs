//! The cause a run record's own `error` field names. A one-line error ranks ahead of the stderr tail, and a several-line
//! error names a cause only when no event and no stderr line does. The record keeps the stderr tail's last characters,
//! so its first line can hold only the end of a progress line; that line is progress, not a cause.

use charliebot_agents::runs::clean_control_characters;

use crate::example::anchor;
use crate::progress::stderr_progress_lines;
use crate::signature::{
  ExtractedCause, banner_only, cause_material, clean, match_cause, verbatim_material,
};

/// The progress lines of the run's stderr tail, which the record's `error` holds cut at its start.
fn progress_ends(stderr: &str) -> Vec<String> {
  stderr_progress_lines(&clean_control_characters(stderr))
}

/// The cause a run record's `error` field names by itself, for ranking ahead of the stderr tail. `stderr` is the
/// run's stderr tail the record's `error` was cut from. A one-line error is the run's own message, so it names its
/// cause as a one-line error event does, verbatim, and a progress line in it names nothing. A several-line error can
/// hold the launch's progress lines, which match cause words too, so it names no cause here, and the events and the
/// stderr tail decide. A blank field, a field of backend notices and a field of the LiteLLM banner name no cause, so
/// they yield `None`.
pub fn record_named_cause(error: &str, stderr: &str) -> Option<ExtractedCause> {
  let material = cause_material(&clean(error))?;
  if material.contains('\n') {
    return None;
  }
  let line = verbatim_material(&material, &progress_ends(stderr))?;
  Some(ExtractedCause::Cause { anchor: anchor(&line), line })
}

/// The cause a run record's `error` field names when no event and no stderr line does. `stderr` is the run's stderr
/// tail the record's `error` was cut from; its progress lines tell a cut progress line from a cut failure line. The
/// field is the run's report of its failure, so its text names the cause whatever its lines are: the first pattern
/// hit names it, and without a hit the material without its progress lines is the cause. A blank field, a field of
/// backend notices and a field of the LiteLLM banner name no cause, so they yield `None`.
///
/// The two record rules stay separate functions. The ranked rule names a one-line message verbatim and skips a
/// several-line one, while this rule names the matched fragment of any text, so one body would need a mode to pick
/// between the two.
pub fn record_error_cause(error: &str, stderr: &str) -> Option<ExtractedCause> {
  let cleaned = clean(error);
  if banner_only(&cleaned) {
    return None;
  }
  let material = cause_material(&cleaned)?;
  let ends = progress_ends(stderr);
  let line = match match_cause(&material, &ends) {
    Some(line) => line,
    None => verbatim_material(&material, &ends)?,
  };
  Some(ExtractedCause::Cause { line, anchor: anchor(&material) })
}
