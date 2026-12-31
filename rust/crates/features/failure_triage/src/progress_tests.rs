//! The progress lines the improve runner prints, and the refusals its `fail` writes under the same prefix. Every
//! progress `printf` of dev/improve/remote-runner.sh and the modules it sources is held here as the line reaches
//! stderr; a runner change that adds a progress line adds it here too.

use super::*;
use crate::signature::{ExtractedCause, extract_run_cause};

/// Every progress line the runner prints today: the step reports of remote-runner.sh, clone-check.sh, target-cache.sh,
/// round-memory.sh, round-cgroup.sh, round-tmpdir.sh, round-agent.sh and review-login.sh, and the progress lines of
/// the other prefixes.
const PROGRESS_LINES: &[&str] = &[
  // remote-runner.sh
  "improve runner: skip branch charliebot/task-1 in /home/synthetic/improve/ux/charlie-bot: no merge base with origin/main",
  "improve runner: skip worktree /home/synthetic/improve/ux/charlie-bot: no merge base with origin/main",
  "improve runner: /home/synthetic/pkg.tar.gz has sha256 aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa, and the vendor publishes bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
  "improve runner: the release rust-v0.77.0 publishes no sha256 digest for codex-package-x86_64-unknown-linux-musl.tar.gz",
  "improve runner: the Claude Code release has no build for mips",
  "improve runner: the Claude Code 2.0.1 manifest publishes no sha256 digest for linux-x64",
  "improve runner: member CLI claude 2.0.1 is installed at /x/bin/claude and reports: 2.0.1 (Claude Code)",
  "improve runner: the review still runs after the agent exited: charliebot backend run pid 11 22; the round fails",
  "improve runner: cannot end the round's scope improve-ux.scope",
  "improve runner: ended the round's scope improve-ux.scope",
  "improve runner: ended the round's scope improve-ux.scope: the processes 11 22 it left went with it",
  "improve runner: cannot keep the round fact /x/launch/fact.json as /y/evidence/fact.json",
  "improve runner: the launch directory /x/launch is kept: the round facts are not all in the evidence directory",
  "improve runner: the round TMPDIR /x/tmp keeps the entries named above",
  "improve runner: the round TMPDIR /x/tmp stays: a process or serve unit of the round is still running",
  "improve runner: cleared the failed scope improve-ux.scope",
  "improve runner: stopped the stale scope improve-ux.scope: its round is over",
  "improve runner: stopped the stale scope improve-ux.scope: its round is over, and the leftover processes 11 22 went with it",
  // clone-check.sh
  "improve runner: removed a stale index lock that no git process uses: /x/.git/index.lock (mtime and size: 2026-01-01 00:00:00.000000000 +0000 123)",
  "improve runner: stashed 3 uncommitted path(s) of the direction clone before its checkout: /x/charlie-bot (stash abc1234: improve/ux sync at 2026-01-01T00:00:00Z, from checked-out commit deadbeef)",
  // target-cache.sh
  "improve runner: target floor: removed the incremental data of ux: free=100MiB floor=50MiB",
  "improve runner: target cache: before=2048MiB action=incremental+directory after=0MiB cap=1024MiB",
  "improve runner: target floor: keeps the cache of ux: its round runs",
  "improve runner: round build directory: removed /x/charlie-bot/rust/target size=512MiB",
  // round-memory.sh
  "improve runner: no oom_kill count in /sys/fs/cgroup/memory.events; the OOM kill count is not recorded",
  "improve runner: no memory.peak for launch abc123; the peak is not recorded",
  "improve runner: whether an OOM kill happened in improve-ux.scope is unknown: its OOM kill count is unreadable, and its result is success",
  "improve runner: the round's scope improve-ux.scope recorded OOM kills: oom_kill 2 under MemoryMax=19G; the round exited 137",
  "improve runner: the round's scope improve-ux.scope ended with result oom-kill under MemoryMax=256M; the round exited 1",
  "improve runner: the command of the OOM kill cannot be named: the round event log /x/events.jsonl is missing",
  "improve runner: the command of the OOM kill cannot be named: the round event log /x/events.jsonl cannot be read",
  "improve runner: the command of the OOM kill cannot be named: no Bash call of the round exited 137 or was left without a result in /x/events.jsonl",
  "improve runner: the round's last Bash call that exited 137 or had no result, the candidate for the OOM kill: cargo build --release",
  "improve runner: the memory peak of improve-ux.scope is 123456789 bytes",
  "improve runner: the memory peak of improve-ux.scope is not readable",
  // round-cgroup.sh
  "improve runner: cannot read the processes of the round cgroup /sys/fs/cgroup/x",
  "improve runner: stopped the guard unit charliebot-fg-call-1 of the call cgroup /x/call-1, because the round ended before its call ended",
  "improve runner: cannot stop the guard unit of the call cgroup /x/call-1",
  "improve runner: sent SIGTERM to the process 1234 that the round left in its cgroup /x, because its owner did not stop it before the round ended: sleep 100",
  "improve runner: ended the process 1234 in the round cgroup /x, because it stayed after SIGTERM: sleep 100",
  "improve runner: cannot end the processes of the round cgroup /x",
  "improve runner: the round cgroup /x still holds processes after cgroup.kill",
  "improve runner: cannot remove the call cgroup /x/call-1",
  "improve runner: cannot remove the round cgroup /x",
  // round-tmpdir.sh
  "improve runner: the round's TMPDIR is not a plain directory: /x/tmp",
  "improve runner: cannot remove an entry of the round TMPDIR: /x/tmp/f",
  // round-agent.sh
  "improve runner: the round ends with no final report: the agent turn named no session, so it cannot continue; /x/report.md is missing; exit 1",
  "improve runner: the round ends with no final report: /x/report.md is missing or empty after 3 continuations; exit 1",
  // review-login.sh
  "improve runner: the renewed review login reached host3",
  "improve runner: cannot send the renewed review login to host3 (status 1); trying again",
  // the other progress prefixes
  "inflight-files: skipped draft pull request #1 on branch b (last updated t): its files make no claim",
  "improve launch: review backend claude-x (cc-y)",
  "improve boundary: the round's boundary held",
  "origin/main fetched 2026-01-01T00:00:00Z into refs/x at deadbeef",
];

/// A sample of the refusals the runner's `fail` writes. They share the `improve runner:` prefix, so the text alone
/// tells them from the step reports.
const REFUSAL_LINES: &[&str] = &[
  "improve runner: the round's evidence directory already exists: /home/synthetic/improve/decoupling/evidence/20261231T0747Z",
  "improve runner: the previous round still runs: unit improve-ux.scope exists",
  "improve runner: the previous round still runs, so the direction clone keeps its checkout: /home/synthetic/improve/x/charlie-bot",
  "improve runner: the direction clone's index lock stays, because git pid(s) 123 use the clone: /x/.git/index.lock",
  "improve runner: cannot stash the direction clone's uncommitted work, so its checkout stops: /x: error: wrote nothing",
  "improve runner: the round's session TMPDIR cannot be emptied before the round starts: /x/tmp",
  "improve runner: cannot read the processes of improve-ux.scope, so the launch cannot tell a live round from a leftover",
  "improve runner: the OOM kill count in /x/facts is not a number: abc",
  "improve runner: member CLI claude: local version 1.0.0, improve host version none; the vendor install failed",
  "improve runner: the round stops before any build and removes no cache: free space on /x is 10MiB, the floor is 50MiB",
  "improve runner: not an improve direction: Bad-Name",
  "improve runner: cannot make the round's record: /x/record",
  "improve launch: the prompt file names no improve direction: dev/improve/x.md",
];

#[test]
fn every_runner_progress_line_is_progress_and_no_refusal_is() {
  for line in PROGRESS_LINES {
    assert!(is_progress_line(line), "not progress: {line}");
    assert!(without_progress_lines(line, &[]).trim().is_empty(), "kept as cause text: {line}");
  }
  for line in REFUSAL_LINES {
    assert!(!is_progress_line(line), "read as progress: {line}");
  }
}

#[test]
fn a_stderr_of_only_progress_lines_names_no_cause() {
  let stderr = PROGRESS_LINES.join("\n");
  let cause = extract_run_cause(&[], None, &stderr, None, None);
  assert!(matches!(cause, ExtractedCause::NoCause { .. }), "{cause:?}");
}

#[test]
fn every_runner_refusal_ranks_ahead_of_the_launch_exit() {
  for line in REFUSAL_LINES {
    let Some(reason) = line.strip_prefix("improve runner: ") else { continue };
    let stderr = format!("{line}\nimprove launch: exited 7 during the round end\n");
    let cause = extract_run_cause(&[], None, &stderr, None, None);
    assert!(
      matches!(&cause, ExtractedCause::Cause { line, .. } if line.contains(reason)),
      "{cause:?}"
    );
  }
}
