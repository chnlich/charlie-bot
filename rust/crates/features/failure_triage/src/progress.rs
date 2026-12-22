//! The progress lines that CharlieBot's own launch, round and inflight scripts write to stderr.
//!
//! A progress line reports a step that ran, such as a claim dropped or a draft skipped, and the class words it carries
//! (`worktree`, a task id's digits) name no failure. Class-word patterns read the text without these lines, and a
//! verbatim cause is taken without them too, so a progress line never becomes a signature. Fragment patterns still read
//! every line, because a fragment names the failure itself, such as a guard refusal or a round's exit.
//!
//! `improve launch:` and `improve trial side:` also write failure lines, such as an exit or a refusal reason. Only the
//! progress texts under those prefixes are listed here.
//!
//! A run record's `error` holds the last characters of the same stderr, so its first line can start inside a progress
//! line and keep only the end of it. For that text a line is progress when a progress line of the stderr tail ends
//! with it; [`stderr_progress_lines`] reads those lines.

use std::borrow::Cow;

const PROGRESS_PREFIXES: [&str; 5] = [
  "inflight-files: ",
  "improve runner: ",
  "improve launch: review backend ",
  "improve boundary: ",
  "origin/main fetched ",
];

fn is_progress_line(line: &str) -> bool {
  let line = line.trim_start();
  PROGRESS_PREFIXES.iter().any(|prefix| line.starts_with(prefix))
}

/// Whether `line` is the cut end of a progress line of the run's stderr tail: `ends` holds those lines, and a line
/// that one of them ends with lost its prefix to the record's character cut.
fn is_cut_progress_line(line: &str, ends: &[String]) -> bool {
  let line = line.trim_end();
  !line.is_empty() && ends.iter().any(|end| end.ends_with(line))
}

/// The text without its progress lines. `ends` holds the progress lines of the run's stderr tail when `text` is the
/// run record's `error`, whose character cut can leave a progress line without its prefix; other texts pass an empty
/// slice. Text with no progress line is returned unchanged.
pub(crate) fn without_progress_lines<'a>(text: &'a str, ends: &[String]) -> Cow<'a, str> {
  let progress = |line: &str| is_progress_line(line) || is_cut_progress_line(line, ends);
  if !text.lines().any(progress) {
    return Cow::Borrowed(text);
  }
  Cow::Owned(text.lines().filter(|line| !progress(line)).collect::<Vec<_>>().join("\n"))
}

/// The progress lines of a run's stderr tail, for reading the run record's `error`: the record keeps the tail's last
/// characters, so its first line can hold only the end of a progress line.
pub(crate) fn stderr_progress_lines(stderr: &str) -> Vec<String> {
  stderr
    .lines()
    .filter(|line| is_progress_line(line))
    .map(|line| line.trim_end().to_string())
    .collect()
}
