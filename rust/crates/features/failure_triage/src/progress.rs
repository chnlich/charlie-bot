//! The progress lines that CharlieBot's own launch, round and in-flight scripts write to stderr.
//!
//! A progress line reports a step that ran, such as a claim dropped or a draft skipped, and the class words it carries
//! (`worktree`, a task id's digits) name no failure. Class-word patterns read the text without these lines, and a
//! verbatim cause is taken without them too, so a progress line never becomes a signature. Fragment patterns still read
//! every line, because a fragment names the failure itself, such as a guard refusal or a round's exit.
//!
//! `improve launch:` and `improve trial side:` also write failure lines, such as an exit or a refusal reason. Only the
//! progress texts under those prefixes are listed here.
//!
//! `improve runner:` is shared the same way: the runner's `fail` writes its refusals under `STDERR_PREFIX`, and the
//! step reports the runner and the modules it sources print carry the same prefix, so the text decides. An
//! `improve runner:` line whose text is no step report is the refusal's reason and stays failure text.
//!
//! A run record's `error` holds the last characters of the same stderr, so its first line can start inside a progress
//! line and keep only the end of it. For that text a line is progress when a progress line of the stderr tail ends
//! with it; [`stderr_progress_lines`] reads those lines.

use std::borrow::Cow;
use std::sync::LazyLock;

use regex::RegexSet;

const PROGRESS_PREFIXES: [&str; 4] = [
  "inflight-files: ",
  "improve launch: review backend ",
  "improve boundary: ",
  "origin/main fetched ",
];

/// The step reports an `improve runner:` line carries, as the text after the prefix, one expression per progress
/// `printf` of the runner and the modules it sources: dev/improve/remote-runner.sh, clone-check.sh, target-cache.sh,
/// round-memory.sh, round-cgroup.sh, round-tmpdir.sh, round-agent.sh and review-login.sh. The runner's `fail` writes
/// its refusals under the same prefix, so a line whose text matches none of these is the refusal's reason, not
/// progress.
const RUNNER_PROGRESS: [&str; 48] = [
  // remote-runner.sh
  "^skip branch \\S+ in .+: no merge base with origin/main$",
  "^skip worktree .+: no merge base with origin/main$",
  "^.+ has sha256 [0-9a-f]{64}, and the vendor publishes [0-9a-f]{64}$",
  "^the release rust-v\\S+ publishes no sha256 digest for .+$",
  "^the Claude Code release has no build for \\S+$",
  "^the Claude Code \\S+ manifest publishes no sha256 digest for \\S+$",
  "^member CLI \\S+ \\S+ is installed at .+ and reports: .*$",
  "^the review still runs after the agent exited: charliebot backend run pid .+; the round fails$",
  "^cannot end the round's scope improve-\\S+\\.scope$",
  "^ended the round's scope improve-\\S+\\.scope(?:: the processes .+ it left went with it)?$",
  "^cannot keep the round fact .+ as .+$",
  "^the launch directory .+ is kept: the round facts are not all in the evidence directory$",
  "^the round TMPDIR .+ keeps the entries named above$",
  "^the round TMPDIR .+ stays: a process or serve unit of the round is still running$",
  "^cleared the failed scope improve-\\S+\\.scope$",
  "^stopped the stale scope improve-\\S+\\.scope: its round is over(?:, and the leftover processes .+ went with it)?$",
  // clone-check.sh
  "^removed a stale index lock that no git process uses: .+ \\(mtime and size: .+\\)$",
  "^stashed \\d+ uncommitted path\\(s\\) of the direction clone before its checkout: .+ \\(stash \\S+: .+\\)$",
  // target-cache.sh
  "^target floor: .+: free=\\d+MiB floor=\\d+MiB$",
  "^target cache: before=\\d+MiB action=\\S+ after=\\d+MiB cap=\\d+MiB$",
  "^target floor: keeps the cache of \\S+: .+$",
  "^round build directory: removed .+ size=\\d+MiB$",
  // round-memory.sh
  "^no oom_kill count in .+; the OOM kill count is not recorded$",
  "^no memory\\.peak for launch .+; the peak is not recorded$",
  "^whether an OOM kill happened in .+ is unknown: its OOM kill count is .+, and its result is .+$",
  "^the round's scope .+ recorded OOM kills: oom_kill .+ under MemoryMax=.+; the round exited .+$",
  "^the round's scope .+ ended with result oom-kill under MemoryMax=.+; the round exited .+$",
  "^the command of the OOM kill cannot be named: the round event log .+ is missing$",
  "^the command of the OOM kill cannot be named: the round event log .+ cannot be read$",
  "^the command of the OOM kill cannot be named: no Bash call of the round exited 137 or was left without a result in .+$",
  "^the round's last Bash call that exited 137 or had no result, the candidate for the OOM kill: .+$",
  "^the memory peak of .+ is \\d+ bytes$",
  "^the memory peak of .+ is not readable$",
  // round-cgroup.sh
  "^cannot read the processes of the round cgroup .+$",
  "^stopped the guard unit charliebot-fg-\\S+ of the call cgroup .+, because the round ended before its call ended$",
  "^cannot stop the guard unit of the call cgroup .+$",
  "^sent SIGTERM to the process \\d+ that the round left in its cgroup .+, because its owner did not stop it before the round ended.*$",
  "^ended the process \\d+ in the round cgroup .+, because it stayed after SIGTERM.*$",
  "^cannot end the processes of the round cgroup .+$",
  "^the round cgroup .+ still holds processes after cgroup\\.kill$",
  "^cannot remove the call cgroup .+$",
  "^cannot remove the round cgroup .+$",
  // round-tmpdir.sh
  "^the round's TMPDIR is not a plain directory: .+$",
  "^cannot remove an entry of the round TMPDIR: .+$",
  // round-agent.sh
  "^the round ends with no final report: the agent turn named no session, so it cannot continue; .+ is missing; exit 1$",
  "^the round ends with no final report: .+ is missing or empty after \\d+ continuations; exit 1$",
  // review-login.sh
  "^the renewed review login reached \\S+$",
  "^cannot send the renewed review login to \\S+ \\(status \\d+\\); trying again$",
];

static RUNNER_PROGRESS_SET: LazyLock<RegexSet> = LazyLock::new(|| {
  RegexSet::new(RUNNER_PROGRESS).expect("every runner progress expression is valid")
});

fn is_progress_line(line: &str) -> bool {
  let line = line.trim_start();
  PROGRESS_PREFIXES.iter().any(|prefix| line.starts_with(prefix))
    || line.strip_prefix("improve runner: ").is_some_and(|text| RUNNER_PROGRESS_SET.is_match(text))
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

#[cfg(test)]
#[path = "progress_tests.rs"]
mod tests;
