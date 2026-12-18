//! The progress lines that CharlieBot's own launch, round and inflight scripts write to stderr.
//!
//! A progress line reports a step that ran, such as a claim dropped or a draft skipped, and the class words it carries
//! (`worktree`, a task id's digits) name no failure. Class-word patterns read the text without these lines, and a
//! verbatim cause is taken without them too, so a progress line never becomes a signature. Fragment patterns still read
//! every line, because a fragment names the failure itself, such as a guard refusal or a round's exit.
//!
//! `improve launch:` and `improve trial side:` also write failure lines, such as an exit or a refusal reason. Only the
//! progress texts under those prefixes are listed here.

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

/// The text without its progress lines. Text with no progress line is returned unchanged.
pub(crate) fn without_progress_lines(text: &str) -> Cow<'_, str> {
  if !text.lines().any(is_progress_line) {
    return Cow::Borrowed(text);
  }
  Cow::Owned(text.lines().filter(|line| !is_progress_line(line)).collect::<Vec<_>>().join("\n"))
}
