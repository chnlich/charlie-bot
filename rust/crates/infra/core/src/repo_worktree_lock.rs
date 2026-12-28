//! The one lock of a repository's worktree records. Every `git worktree add`, `remove` and `prune` that CharlieBot
//! runs holds it: a `prune` deletes the record of an `add` that has not written it yet, and an `add` reads the records
//! that another one is still writing.
//!
//! It is a file lock in the repository's common git directory, so every process and every linked worktree of the
//! repository takes the same one. It ends when its guard drops or its holder exits. The descriptor closes on exec, so no
//! spawned process keeps it. The lock's path is read from the files git keeps, so finding it starts no git process: one
//! takes tens of milliseconds in a repository with a large config. A caller holds the guard around its git commands alone, and takes no second one while it
//! holds one: that second wait would last to its bound.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use crate::git::GIT_DIR_NAME;

/// The lock file's name in the common git directory.
pub const LOCK_FILE_NAME: &str = "charliebot-worktree.lock";
/// How long a caller with no deadline of its own waits.
pub const WAIT: Duration = Duration::from_secs(120);
/// A waiter's first poll. Each next one waits twice as long, up to `POLL_MAX`: most holds end within milliseconds.
const POLL_FIRST: Duration = Duration::from_millis(1);
const POLL_MAX: Duration = Duration::from_millis(10);

/// The held lock of one repository.
#[derive(Debug)]
pub struct RepoWorktreeLock {
  _file: File,
}

/// The lock of the repository that holds `repo`, or an error that names the lock after [`WAIT`].
pub async fn lock(repo: &Path) -> io::Result<RepoWorktreeLock> {
  let deadline = Instant::now() + WAIT;
  match lock_by(repo, deadline).await? {
    Some(lock) => Ok(lock),
    None => Err(still_held(&lock_path(repo)?, WAIT)),
  }
}

/// The lock of the repository that holds `repo`, or `None` when another holder still has it at `deadline`.
pub async fn lock_by(repo: &Path, deadline: Instant) -> io::Result<Option<RepoWorktreeLock>> {
  let path = lock_path(repo)?;
  let file = open(&path)?;
  let mut poll = POLL_FIRST;
  while !try_take(&file, &path)? {
    if Instant::now() >= deadline {
      return Ok(None);
    }
    tokio::time::sleep(poll).await;
    poll = (poll * 2).min(POLL_MAX);
  }
  Ok(Some(RepoWorktreeLock { _file: file }))
}

/// [`lock`] for a caller outside an async runtime, or in a `Drop`, with its own bound.
pub fn lock_blocking(repo: &Path, wait: Duration) -> io::Result<RepoWorktreeLock> {
  let path = lock_path(repo)?;
  let file = open(&path)?;
  let deadline = Instant::now() + wait;
  let mut poll = POLL_FIRST;
  while !try_take(&file, &path)? {
    if Instant::now() >= deadline {
      return Err(still_held(&path, wait));
    }
    thread::sleep(poll);
    poll = (poll * 2).min(POLL_MAX);
  }
  Ok(RepoWorktreeLock { _file: file })
}

/// The lock file's path in the common git directory of the repository that holds `repo`: the `.git` directory of a main
/// checkout, the directory that a linked worktree's `.git` file leads to through `commondir`, or a bare repository.
fn lock_path(repo: &Path) -> io::Result<PathBuf> {
  let failed = |why: String| {
    io::Error::other(format!("cannot find the worktree lock of {}: {why}", repo.display()))
  };
  let start = repo.canonicalize().map_err(|error| failed(error.to_string()))?;
  for directory in start.ancestors() {
    let entry = directory.join(GIT_DIR_NAME);
    let git_dir = if entry.is_dir() {
      entry
    } else if entry.is_file() {
      let text = fs::read_to_string(&entry).map_err(|error| failed(error.to_string()))?;
      let named = text
        .strip_prefix("gitdir: ")
        .ok_or_else(|| failed(format!("{} names no gitdir", entry.display())))?;
      directory.join(named.trim_end_matches('\n'))
    } else if directory.join("HEAD").is_file() && directory.join("objects").is_dir() {
      directory.to_path_buf()
    } else {
      continue;
    };
    let common = match fs::read_to_string(git_dir.join("commondir")) {
      Ok(text) => git_dir.join(text.trim_end_matches('\n')),
      Err(error) if error.kind() == ErrorKind::NotFound => git_dir,
      Err(error) => return Err(failed(error.to_string())),
    };
    return Ok(common.join(LOCK_FILE_NAME));
  }
  Err(failed("it is in no git repository".to_string()))
}

fn open(path: &Path) -> io::Result<File> {
  OpenOptions::new().create(true).truncate(false).write(true).open(path).map_err(|error| {
    io::Error::new(
      error.kind(),
      format!("cannot open the worktree lock {}: {error}", path.display()),
    )
  })
}

/// Whether this call took the lock.
fn try_take(file: &File, path: &Path) -> io::Result<bool> {
  match file.try_lock() {
    Ok(()) => Ok(true),
    Err(TryLockError::WouldBlock) => Ok(false),
    Err(TryLockError::Error(error)) => Err(io::Error::new(
      error.kind(),
      format!("cannot take the worktree lock {}: {error}", path.display()),
    )),
  }
}

fn still_held(path: &Path, wait: Duration) -> io::Error {
  io::Error::new(
    ErrorKind::TimedOut,
    format!(
      "the worktree lock {} was still held after {} s: another process is adding, removing or pruning a worktree of \
       this repository",
      path.display(),
      wait.as_secs()
    ),
  )
}

#[cfg(test)]
mod tests {
  use super::*;

  #[tokio::test]
  async fn a_linked_worktree_shares_the_lock_and_the_wait_ends_with_the_locks_name() {
    let root = tempfile::tempdir().expect("temporary directory is available");
    let repo = root.path().join("repo");
    let linked = root.path().join("linked");
    let git = |args: &[&str]| {
      let output = crate::git::command_in(root.path()).args(args).output().expect("git runs");
      assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    };
    git(&["init", "-q", "repo"]);
    git(&[
      "-C",
      "repo",
      "-c",
      "user.name=Synthetic",
      "-c",
      "user.email=synthetic@example.test",
      "commit",
      "-q",
      "--allow-empty",
      "-m",
      "seed",
    ]);
    git(&["-C", "repo", "worktree", "add", "-q", "--detach", "../linked"]);

    let held = lock(&repo).await.expect("the lock is free");
    assert!(lock_by(&linked, Instant::now()).await.expect("the lock opens").is_none());
    let error = lock_blocking(&linked, Duration::ZERO).expect_err("the lock is held");
    assert!(error.to_string().contains(LOCK_FILE_NAME), "{error}");
    drop(held);
    lock_blocking(&linked, Duration::ZERO).expect("the drop released it");

    // A bare repository keeps the lock at its root, where `flock` callers name it.
    git(&["init", "-q", "--bare", "mirror"]);
    let mirror = root.path().join("mirror");
    lock_blocking(&mirror, Duration::ZERO).expect("the lock is free");
    assert!(mirror.join(LOCK_FILE_NAME).is_file());
  }
}
