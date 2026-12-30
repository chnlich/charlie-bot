//! Task-branch push diagnostics, including a dry run with the same lease, and the passing causes of a failed
//! base-branch fetch. The retry of the task-branch push is `land::task_branch`.

use std::path::Path;
use std::time::Duration;

use crate::fetch_retry::is_passing_fetch_failure;
use crate::git;

/// The passing causes of a base-branch fetch: a dead connection (`PushRejection::Transport`, so no timeout) and a
/// passing fetch failure (`fetch_retry::is_passing_fetch_failure`).
pub(crate) fn is_passing_base_fetch_failure(stderr: &str) -> bool {
  push_rejection_kind(stderr) == PushRejection::Transport || is_passing_fetch_failure(stderr)
}

/// One push of the worktree's HEAD to `branch` under `lease`. A push that timed out or lost its connection returns at
/// once with its own output: a dry run would wait on the same origin, and `land::task_branch` tries the push again. Any
/// other refusal gets a dry run, which tells a refusal of the server from a failure of the push itself.
pub(crate) async fn push_task_branch(
  worktree: &Path,
  remote: &str,
  branch: &str,
  refspec: &str,
  lease: &str,
  timeout: Duration,
) -> anyhow::Result<()> {
  let (ok, stdout, stderr) =
    git::git_output(worktree, &["push", lease, remote, refspec], timeout, "git push task branch")
      .await;
  if ok {
    return Ok(());
  }
  let kind = push_rejection_kind(&stderr);
  if matches!(kind, PushRejection::Timeout | PushRejection::Transport) {
    anyhow::bail!(
      "pushing task branch {branch} failed ({kind:?}): push stdout:\n{stdout}\npush stderr:\n{stderr}"
    )
  }
  let (dry_ok, dry_stdout, dry_stderr) = git::git_output(
    worktree,
    &["push", "--dry-run", lease, remote, refspec],
    timeout,
    "git push --dry-run",
  )
  .await;
  let (kind, detail) = if dry_ok {
    (PushRejection::Refused, "server-side refusal; not NonFastForward, Transport, or Auth")
  } else {
    (push_rejection_kind(&format!("{stderr}\n{dry_stderr}")), "push and dry-run both failed")
  };
  anyhow::bail!(
    "pushing task branch {branch} failed ({kind:?}): {detail}\n\
     push stdout:\n{stdout}\npush stderr:\n{stderr}\n\
     dry-run stdout:\n{dry_stdout}\ndry-run stderr:\n{dry_stderr}"
  )
}

/// The push-to-base rejection class: a repository rule (GH013) or branch protection (GH006) makes a gated landing merge
/// its pull request (`land::pr_merge`), and an ungated one answers `pr-merge-required`. Only git's own non-fast-forward report can start a verification; every other
/// refusal — a local or remote hook included — ends the landing at once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PushRejection {
  NonFastForward,
  RepositoryRules,
  Timeout,
  Transport,
  Auth,
  Refused,
}

/// stderr fragments git prints when the remote's own check rejects the pushed sha as not a
/// descendant of its tip.
const NON_FAST_FORWARD_MARKERS: [&str; 3] = ["non-fast-forward", "fetch first", "stale info"];

/// The two fragments receive-pack prints when the ref moved between the push's advertisement and
/// its update transaction — the lease check of a lost push race. Both must appear, so a hook or a
/// local lock failure that echoes only `cannot lock ref` stays a plain refusal.
const LEASE_CHECK_MARKERS: [&str; 2] = ["cannot lock ref", "but expected"];

/// stderr fragments of timed-out remote operations, including an SSH connection timeout.
const TIMEOUT_MARKERS: [&str; 2] = ["timed out", "timeout"];

/// stderr fragments of a dead or unreachable connection: handshake resets, DNS and TCP failures,
/// mid-transfer failures, and git's "could not read from remote repository" closer.
const TRANSPORT_MARKERS: [&str; 12] = [
  "connection reset",
  "connection refused",
  "could not resolve hostname",
  "temporary failure in name resolution",
  "no route to host",
  "network is unreachable",
  "kex_exchange_identification",
  "could not read from remote repository",
  "the remote end hung up unexpectedly",
  "early eof",
  "rpc failed",
  "broken pipe",
];

/// stderr fragments of a refused login: ssh publickey and https credential rejections.
const AUTH_MARKERS: [&str; 2] = ["permission denied", "authentication failed"];

pub(crate) fn push_rejection_kind(stderr: &str) -> PushRejection {
  let lowered = stderr.to_lowercase();
  if lowered.contains("gh013")
    || lowered.contains("repository rule")
    || lowered.contains("rule violations")
    || lowered.contains("gh006")
    || lowered.contains("protected branch hook declined")
  {
    PushRejection::RepositoryRules
  } else if NON_FAST_FORWARD_MARKERS.iter().any(|marker| lowered.contains(marker))
    || LEASE_CHECK_MARKERS.iter().all(|marker| lowered.contains(marker))
  {
    PushRejection::NonFastForward
  } else if TIMEOUT_MARKERS.iter().any(|marker| lowered.contains(marker)) {
    PushRejection::Timeout
  } else if AUTH_MARKERS.iter().any(|marker| lowered.contains(marker)) {
    PushRejection::Auth
  } else if TRANSPORT_MARKERS.iter().any(|marker| lowered.contains(marker)) {
    PushRejection::Transport
  } else {
    PushRejection::Refused
  }
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::path::{Path, PathBuf};
  use std::process::Command;
  use std::time::Duration;

  use charliebot_shell_harness::write_executable;

  use super::{
    PushRejection, is_passing_base_fetch_failure, push_rejection_kind, push_task_branch,
  };
  use crate::fetch_retry::{FETCH_ATTEMPTS, retry_fetch};

  #[test]
  fn a_ruleset_and_a_branch_protection_refusal_are_both_repository_rules() {
    for stderr in [
      "remote: error: GH013: Repository rule violations found for refs/heads/main",
      "remote: error: GH006: Protected branch update failed for refs/heads/main.",
      "! [remote rejected] main -> main (protected branch hook declined)",
    ] {
      assert_eq!(push_rejection_kind(stderr), PushRejection::RepositoryRules, "{stderr}");
    }
  }

  /// A call that fails with *stderr* on each of its first *failures* tries, then succeeds; returns the result and
  /// the number of tries.
  async fn tries(failures: usize, stderr: &str) -> ((bool, String, String), usize) {
    let calls = std::cell::Cell::new(0);
    let result = retry_fetch(Duration::ZERO, is_passing_base_fetch_failure, || {
      calls.set(calls.get() + 1);
      let failed = calls.get() <= failures;
      async move {
        if failed {
          (false, String::new(), stderr.to_string())
        } else {
          (true, "done".to_string(), String::new())
        }
      }
    })
    .await;
    (result, calls.get())
  }

  #[tokio::test]
  async fn a_dead_connection_is_tried_again_and_a_later_success_is_the_result() {
    let reset = "kex_exchange_identification: read: Connection reset by peer\nfatal: Could not read from remote repository.";
    let ((ok, stdout, _), calls) = tries(2, reset).await;
    assert!(ok && stdout == "done", "the third try succeeds");
    assert_eq!(calls, 3);
  }

  #[tokio::test]
  async fn a_connection_that_stays_dead_ends_after_the_bounded_tries_with_gits_stderr() {
    let ((ok, _, stderr), calls) =
      tries(usize::MAX, "fatal: the remote end hung up unexpectedly").await;
    assert!(!ok);
    assert_eq!(calls, FETCH_ATTEMPTS);
    assert_eq!(stderr, "fatal: the remote end hung up unexpectedly");
  }

  #[tokio::test]
  async fn a_refusal_an_auth_failure_and_a_timeout_are_never_tried_again() {
    for stderr in [
      "remote: pre-receive hook declined\nerror: failed to push some refs",
      "git@host: Permission denied (publickey).\nfatal: Could not read from remote repository.",
      "ssh: connect to host example.test port 22: Connection timed out",
      "! [rejected] task -> task (non-fast-forward)",
    ] {
      let ((ok, _, kept), calls) = tries(usize::MAX, stderr).await;
      assert!(!ok);
      assert_eq!((calls, kept.as_str()), (1, stderr), "one try for: {stderr}");
    }
  }

  /// git's stderr when another fetch in the same repository moved the ref first.
  const MOVED_REF: &str = "error: cannot lock ref 'refs/remotes/origin/main': is at c898cb8206 but expected 47c4acbfdb\n\
    ! 47c4acbfdb..c898cb8206  main -> origin/main  (unable to update local ref)";
  const LOCKED_REF: &str = "error: cannot lock ref 'refs/remotes/origin/main': Unable to create \
    '/repo/.git/refs/remotes/origin/main.lock': File exists.";

  #[tokio::test]
  async fn a_contended_tracking_ref_is_tried_again_within_the_bound() {
    for stderr in [MOVED_REF, LOCKED_REF] {
      let ((ok, _, _), calls) = tries(1, stderr).await;
      assert!(ok && calls == 2, "a second try succeeds after: {stderr}");
      let ((ok, _, kept), calls) = tries(usize::MAX, stderr).await;
      assert_eq!((ok, calls, kept.as_str()), (false, FETCH_ATTEMPTS, stderr));
    }
  }

  #[tokio::test]
  async fn a_ref_failure_that_no_other_local_process_caused_is_not_tried_again() {
    for stderr in [
      "remote: error: cannot lock ref 'refs/remotes/origin/main': is at c898cb8206 but expected 47c4acbfdb",
      "error: cannot lock ref 'refs/heads/main': is at c898cb8206 but expected 47c4acbfdb",
      "error: cannot lock ref 'refs/remotes/origin/main': Permission denied",
    ] {
      let (_, calls) = tries(usize::MAX, stderr).await;
      assert_eq!(calls, 1, "one try for: {stderr}");
    }
  }

  fn git(dir: &Path, args: &[&str]) {
    let output = Command::new("git").current_dir(dir).args(args).output().unwrap();
    assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
  }

  fn fixture(root: &Path) -> (PathBuf, PathBuf) {
    let origin = root.join("origin.git");
    git(root, &["init", "--bare", "--initial-branch=main", origin.to_str().unwrap()]);
    let work = root.join("work");
    git(root, &["clone", origin.to_str().unwrap(), work.to_str().unwrap()]);
    fs::write(work.join("tracked"), "content\n").unwrap();
    git(&work, &["add", "tracked"]);
    git(
      &work,
      &["-c", "user.name=Test", "-c", "user.email=test@example.invalid", "commit", "-m", "test"],
    );
    git(&work, &["switch", "-c", "task"]);
    (origin, work)
  }

  fn hook(path: &Path, script: &str) {
    write_executable(path, script);
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn client_hook_output_is_retained_in_both_attempts() {
    let root = tempfile::tempdir().unwrap();
    let (_, work) = fixture(root.path());
    hook(
      &work.join(".git/hooks/pre-push"),
      "#!/bin/sh\nprintf '  client stdout\\n'\nprintf '  client stderr\\n' >&2\nexit 1\n",
    );
    let error = push_task_branch(
      &work,
      "origin",
      "task",
      "task",
      "--force-with-lease=refs/heads/task:",
      Duration::from_secs(30),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(error.contains("Refused"), "{error}");
    assert!(!error.contains("NonFastForward") && !error.contains("base moved"), "{error}");
    assert_eq!(error.matches("  client stdout\n").count(), 2, "{error}");
    assert_eq!(error.matches("  client stderr\n").count(), 2, "{error}");
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn server_hook_refusal_is_reported_when_dry_run_succeeds() {
    let root = tempfile::tempdir().unwrap();
    let (origin, work) = fixture(root.path());
    hook(
      &origin.join("hooks/pre-receive"),
      "#!/bin/sh\necho 'authentication failed: server policy refusal'\nexit 1\n",
    );
    hook(&work.join(".git/hooks/pre-push"), "#!/bin/sh\necho client-ok\necho client-note >&2\n");
    let error = push_task_branch(
      &work,
      "origin",
      "task",
      "task",
      "--force-with-lease=refs/heads/task:",
      Duration::from_secs(30),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(error.contains("(Refused): server-side refusal"), "{error}");
    assert!(!error.contains("(Auth)"), "{error}");
    assert!(error.contains("not NonFastForward, Transport, or Auth"), "{error}");
    assert!(error.contains("authentication failed: server policy refusal"), "{error}");
    assert_eq!(error.matches("client-ok\n").count(), 2, "{error}");
    assert_eq!(error.matches("client-note\n").count(), 2, "{error}");
  }
}
