//! The shared, bounded Git subprocess path for task Git operations.

use std::path::Path;
use std::time::Duration;

/// Timeout for each read-class git subprocess.
pub(crate) const SUBPROCESS_GIT_READ_TIMEOUT_ASYNC: Duration = Duration::from_secs(30);

/// The spawn-and-capture outcome of one git subprocess: raw pipes plus the exit code.
pub(crate) struct GitProc {
  pub(crate) returncode: i32,
  pub(crate) stdout: Vec<u8>,
  pub(crate) stderr: Vec<u8>,
}

/// Why a git subprocess produced no result: the pipes were read past the caller's limit, or the spawn failed.
pub(crate) enum GitProcError {
  TimedOut,
  Spawn(String),
}

impl GitProcError {
  pub(crate) fn text(&self) -> String {
    match self {
      // A timeout has no message, so its text is empty.
      Self::TimedOut => String::new(),
      Self::Spawn(error) => error.clone(),
    }
  }
}

/// Run git in `repo_path` with `args`, reading both pipes under `limit`, through the core git owner's timed run.
/// The timeout surfaces as [`GitProcError::TimedOut`] so each caller keeps its own timeout policy.
pub(crate) async fn git_proc_bytes(
  repo_path: &Path,
  args: &[&str],
  limit: Duration,
) -> Result<GitProc, GitProcError> {
  git_proc_bytes_with_env(repo_path, args, &[], limit).await
}

pub(crate) async fn git_proc_bytes_with_env(
  repo_path: &Path,
  args: &[&str],
  env: &[(&str, &str)],
  limit: Duration,
) -> Result<GitProc, GitProcError> {
  match charliebot_core::git::output_within(repo_path, args, None, env, limit).await {
    Ok(Some(output)) => Ok(GitProc {
      returncode: output.status.code().unwrap_or(-1),
      stdout: output.stdout,
      stderr: output.stderr,
    }),
    Ok(None) => Err(GitProcError::TimedOut),
    Err(error) => Err(GitProcError::Spawn(error.to_string())),
  }
}
