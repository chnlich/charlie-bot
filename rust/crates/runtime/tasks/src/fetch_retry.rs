//! The bounded retry of a fetch that failed on a passing cause, and what those causes are: a contended remote-tracking
//! ref, or a worktree HEAD that a `git worktree add` of the same clone is still writing. The task, landing, delegation
//! and cron fetches all use it, so it depends on none of them.

use std::future::Future;
use std::process::Output;
use std::time::Duration;

/// How many times one fetch runs when each try fails on a passing cause.
pub(crate) const FETCH_ATTEMPTS: usize = 3;
/// The pause between two tries of such a fetch.
pub const FETCH_RETRY_PAUSE: Duration = Duration::from_secs(5);

/// Run a fetch again while it fails with a stderr that `passing` accepts, up to `FETCH_ATTEMPTS` tries. A fetch writes
/// nothing on origin, so repeating it is safe. Every other failure returns at once. The task-branch push never runs
/// through here.
pub(crate) async fn retry_fetch<Call, Run>(
  pause: Duration,
  passing: fn(&str) -> bool,
  mut call: Call,
) -> (bool, String, String)
where
  Call: FnMut() -> Run,
  Run: Future<Output = (bool, String, String)>,
{
  let mut attempt = 1;
  loop {
    let (ok, stdout, stderr) = call().await;
    if ok || attempt == FETCH_ATTEMPTS || !passing(&stderr) {
      return (ok, stdout, stderr);
    }
    report_retry(attempt, &stderr);
    attempt += 1;
    tokio::time::sleep(pause).await;
  }
}

/// Run a blocking fetch again while another process holds a state the fetch reads — its remote-tracking ref or a
/// worktree HEAD a `git worktree add` is still writing — up to `FETCH_ATTEMPTS` tries. Every other failure, `call`'s
/// error included, returns at once.
pub fn retry_contended_fetch<E>(
  pause: Duration,
  mut call: impl FnMut() -> Result<Output, E>,
) -> Result<Output, E> {
  let mut attempt = 1;
  loop {
    let output = call()?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    if output.status.success() || attempt == FETCH_ATTEMPTS || !is_passing_fetch_failure(&stderr) {
      return Ok(output);
    }
    report_retry(attempt, &stderr);
    attempt += 1;
    std::thread::sleep(pause);
  }
}

fn report_retry(attempt: usize, stderr: &str) {
  eprintln!("the fetch from origin failed (try {attempt} of {FETCH_ATTEMPTS}): {}", stderr.trim());
}

/// Whether a failed fetch is a passing cause worth another try: a remote-tracking ref another local process moved or
/// locked ([`is_contended_tracking_ref`]), or a worktree HEAD that a `git worktree add` of the same clone was still
/// writing ([`is_worktree_head_race`]). Only git's own local report counts: a remote's line reaches stderr behind
/// `remote:`.
pub(crate) fn is_passing_fetch_failure(stderr: &str) -> bool {
  is_contended_tracking_ref(stderr) || is_worktree_head_race(stderr)
}

/// Whether another process moved or locked a remote-tracking ref while this fetch wrote it. Only git's own local report
/// counts: a remote's refusal reaches stderr behind `remote:`.
fn is_contended_tracking_ref(stderr: &str) -> bool {
  stderr.lines().any(|line| {
    line.starts_with("error: cannot lock ref 'refs/remotes/")
      && (line.contains("but expected")
        || (line.contains("Unable to create '") && line.contains(".lock': File exists")))
  })
}

/// Whether a `git worktree add` of the same clone held a worktree HEAD that names no object while this fetch's
/// connectivity check read the HEAD of every worktree. The add writes that placeholder before it finishes, and the
/// check fails for the length of the add. Git reports it on stderr without a `remote:` prefix.
fn is_worktree_head_race(stderr: &str) -> bool {
  stderr.lines().any(|line| {
    !line.starts_with("remote:")
      && line.starts_with("fatal: bad object worktrees/")
      && line.ends_with("/HEAD")
  })
}

#[cfg(test)]
mod tests {
  use std::cell::Cell;
  use std::time::Duration;

  use super::*;

  /// The two stderr lines a fetch prints when it meets a `git worktree add`'s half-written HEAD, as recorded.
  const WORKTREE_HEAD: &str = "fatal: bad object worktrees/pre-land-tree/HEAD\n\
                                error: file:///tmp/origin.git did not send all necessary objects";

  /// A fetch result that failed with `stderr`.
  fn failed(stderr: &str) -> (bool, String, String) {
    (false, String::new(), stderr.to_string())
  }

  /// A fetch that fails its first try on the recorded worktree-HEAD text and passes on the second is tried again.
  #[tokio::test]
  async fn a_fetch_that_meets_a_worktree_head_is_tried_again() {
    let tries = Cell::new(0);
    let (ok, _, _) = retry_fetch(Duration::ZERO, is_passing_fetch_failure, || {
      tries.set(tries.get() + 1);
      let attempt = tries.get();
      async move {
        if attempt == 1 { failed(WORKTREE_HEAD) } else { (true, String::new(), String::new()) }
      }
    })
    .await;
    assert!(ok);
    assert_eq!(tries.get(), 2);
  }

  /// A worktree HEAD that stays bad ends after the bounded tries, with git's own text.
  #[tokio::test]
  async fn a_worktree_head_that_stays_bad_ends_in_gits_text() {
    let tries = Cell::new(0);
    let (ok, _, stderr) = retry_fetch(Duration::ZERO, is_passing_fetch_failure, || {
      tries.set(tries.get() + 1);
      async { failed(WORKTREE_HEAD) }
    })
    .await;
    assert!(!ok);
    assert_eq!(stderr, WORKTREE_HEAD);
    assert_eq!(tries.get(), FETCH_ATTEMPTS);
  }

  /// A line that a remote sent, behind `remote:`, with the same words is not git's local report and is not retried.
  #[tokio::test]
  async fn a_remote_line_with_the_same_words_is_not_retried() {
    let tries = Cell::new(0);
    let (ok, _, _) = retry_fetch(Duration::ZERO, is_passing_fetch_failure, || {
      tries.set(tries.get() + 1);
      async { failed("remote: fatal: bad object worktrees/pre-land-tree/HEAD") }
    })
    .await;
    assert!(!ok);
    assert_eq!(tries.get(), 1);
  }

  /// A `bad object` that names no worktree HEAD — a commit the clone does not hold — is not retried.
  #[tokio::test]
  async fn an_unrelated_bad_object_is_not_retried() {
    let tries = Cell::new(0);
    let (ok, _, _) = retry_fetch(Duration::ZERO, is_passing_fetch_failure, || {
      tries.set(tries.get() + 1);
      async { failed("fatal: bad object deadbeefdeadbeefdeadbeefdeadbeefdeadbeef") }
    })
    .await;
    assert!(!ok);
    assert_eq!(tries.get(), 1);
  }
}
