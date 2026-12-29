//! The bounded retry of a fetch that failed on a passing cause, and what a contended remote-tracking ref is. The task,
//! landing, delegation and cron fetches all use it, so it depends on none of them.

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

/// Run a blocking fetch again while another process holds its remote-tracking ref, up to `FETCH_ATTEMPTS` tries. Every
/// other failure, `call`'s error included, returns at once.
pub fn retry_contended_fetch<E>(
  pause: Duration,
  mut call: impl FnMut() -> Result<Output, E>,
) -> Result<Output, E> {
  let mut attempt = 1;
  loop {
    let output = call()?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    if output.status.success() || attempt == FETCH_ATTEMPTS || !is_contended_tracking_ref(&stderr) {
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

/// Whether another process moved or locked a remote-tracking ref while this fetch wrote it. Only git's own local report
/// counts: a remote's refusal reaches stderr behind `remote:`.
pub(crate) fn is_contended_tracking_ref(stderr: &str) -> bool {
  stderr.lines().any(|line| {
    line.starts_with("error: cannot lock ref 'refs/remotes/")
      && (line.contains("but expected")
        || (line.contains("Unable to create '") && line.contains(".lock': File exists")))
  })
}
