//! The one lock of a repository's worktree records. Every `git worktree add`, `remove` and `prune` that CharlieBot
//! runs holds it: a `prune` deletes the record of an `add` that has not written it yet, and an `add` reads the records
//! that another one is still writing.
//!
//! It is a file lock in the repository's common git directory, so every process and every linked worktree of the
//! repository takes the same one. It ends when its guard drops or its holder exits. The descriptor closes on exec, so no
//! spawned process keeps it. The lock's path is read from the files git keeps, so finding it starts no git process: one
//! takes tens of milliseconds in a repository with a large config. A caller holds the guard around its git commands alone, and takes no second one while it
//! holds one: that second wait would last to its bound.
//!
//! No holder writes or deletes a worktree's files: that takes minutes on a loaded disk, and every other holder waits.
//! An add runs `git worktree add --no-checkout` under the lock and checks out after it. A removal moves the directory
//! away ([`SetAside`]) and drops git's record under the lock, and deletes the files after it.

use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use nix::errno::Errno;
use nix::fcntl::{Flock, FlockArg};
use uuid::Uuid;

use crate::git::{GIT_DIR_NAME, TRASH_DIR_NAME};
use crate::git_dirs::{common_dir_of, git_dir_at, linked_git_dir};

/// The lock file's name in the common git directory.
pub const LOCK_FILE_NAME: &str = "charliebot-worktree.lock";
/// How long a caller with no deadline of its own waits.
pub const WAIT: Duration = Duration::from_secs(120);
/// A waiter's first poll. Each next one waits twice as long, up to `POLL_MAX`: most holds end within milliseconds.
const POLL_FIRST: Duration = Duration::from_millis(1);
const POLL_MAX: Duration = Duration::from_millis(10);

/// The held lock of one repository. Its drop unlocks the file. A close alone would not release the lock while a child
/// that another thread has just forked still holds a copy of the descriptor.
#[derive(Debug)]
pub struct RepoWorktreeLock {
  _file: Flock<File>,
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
  let mut file = open(&path)?;
  let mut poll = POLL_FIRST;
  loop {
    match try_take(file, &path)? {
      Ok(lock) => return Ok(Some(lock)),
      Err(waiting) => file = waiting,
    }
    if Instant::now() >= deadline {
      return Ok(None);
    }
    tokio::time::sleep(poll).await;
    poll = (poll * 2).min(POLL_MAX);
  }
}

/// [`lock`] for a caller outside an async runtime, or in a `Drop`, with its own bound.
pub fn lock_blocking(repo: &Path, wait: Duration) -> io::Result<RepoWorktreeLock> {
  let path = lock_path(repo)?;
  let mut file = open(&path)?;
  let deadline = Instant::now() + wait;
  let mut poll = POLL_FIRST;
  loop {
    match try_take(file, &path)? {
      Ok(lock) => return Ok(lock),
      Err(waiting) => file = waiting,
    }
    if Instant::now() >= deadline {
      return Err(still_held(&path, wait));
    }
    thread::sleep(poll);
    poll = (poll * 2).min(POLL_MAX);
  }
}

/// A worktree's directory, moved into `.trash` beside it, where `charliebot gc-trash` finds one that a stopped process
/// left. The caller holds the repository's lock for the move and for the git command that drops the record, then
/// releases it and calls [`SetAside::delete`].
#[derive(Debug)]
pub struct SetAside {
  from: PathBuf,
  to: PathBuf,
}

impl SetAside {
  /// Moves the worktree at `worktree` away, or `None` when nothing is there. A directory whose `.git` file and git
  /// record do not name each other is refused and stays: git's own removal refuses it, but cannot check a directory
  /// that is gone.
  pub fn take(worktree: &Path) -> io::Result<Option<Self>> {
    if worktree.symlink_metadata().is_err() {
      return Ok(None);
    }
    let dot_git = worktree.join(GIT_DIR_NAME);
    let refused = |why: String| {
      io::Error::other(format!("validation failed, cannot remove {}: {why}", worktree.display()))
    };
    let record =
      linked_git_dir(&dot_git).map_err(|error| refused(format!("{GIT_DIR_NAME}: {error}")))?;
    let back = std::fs::read_to_string(record.join("gitdir"))
      .map_err(|error| refused(format!("its record {}: {error}", record.display())))?;
    let back = record.join(back.trim_end_matches(['\n', '\r']));
    if back.canonicalize().ok() != dot_git.canonicalize().ok() {
      return Err(refused(format!("its record names {}", back.display())));
    }
    let (Some(parent), Some(name)) = (worktree.parent(), worktree.file_name()) else {
      return Err(refused("the path has no parent directory".to_string()));
    };
    let trash = parent.join(TRASH_DIR_NAME);
    let to = trash.join(format!("{}-{}", name.to_string_lossy(), Uuid::new_v4()));
    let mut attempt = 1;
    loop {
      std::fs::create_dir_all(&trash)?;
      match std::fs::rename(worktree, &to) {
        Ok(()) => break,
        // Another removal's [`SetAside::delete`] took the empty `.trash` between the two calls.
        Err(error) if error.kind() == ErrorKind::NotFound && attempt < 3 => attempt += 1,
        Err(error) => return Err(error),
      }
    }
    Ok(Some(Self { from: worktree.to_path_buf(), to }))
  }

  /// Puts the directory back, for a removal that git refused.
  pub fn restore(self) -> io::Result<()> {
    std::fs::rename(&self.to, &self.from)
  }

  /// Deletes the files, and `.trash` once it is empty. The error names the directory that stays.
  pub fn delete(self) -> io::Result<()> {
    std::fs::remove_dir_all(&self.to).map_err(|error| {
      io::Error::new(error.kind(), format!("cannot delete {}: {error}", self.to.display()))
    })?;
    if let Some(trash) = self.to.parent() {
      // It stays while another removal's directory is in it, which is no failure of this one.
      let _ = std::fs::remove_dir(trash);
    }
    Ok(())
  }
}

/// The lock file's path in the common git directory of the repository that holds `repo`: the `.git` directory of a main
/// checkout, the directory that a linked worktree's `.git` file leads to through `commondir`, or a bare repository.
fn lock_path(repo: &Path) -> io::Result<PathBuf> {
  let failed = |why: String| {
    io::Error::other(format!("cannot find the worktree lock of {}: {why}", repo.display()))
  };
  let start = repo.canonicalize().map_err(|error| failed(error.to_string()))?;
  for directory in start.ancestors() {
    let Some(git_dir) = git_dir_at(directory).map_err(|error| failed(error.to_string()))? else {
      continue;
    };
    let common = common_dir_of(&git_dir).map_err(|error| failed(error.to_string()))?;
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

/// The lock when this call took it, or `file` again when another holder has the lock.
fn try_take(file: File, path: &Path) -> io::Result<Result<RepoWorktreeLock, File>> {
  match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
    Ok(file) => Ok(Ok(RepoWorktreeLock { _file: file })),
    Err((file, Errno::EWOULDBLOCK)) => Ok(Err(file)),
    Err((_, errno)) => {
      let error = io::Error::from(errno);
      Err(io::Error::new(
        error.kind(),
        format!("cannot take the worktree lock {}: {error}", path.display()),
      ))
    }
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
