//! Worktree directory lock shared between task cleanup and `disk-sweep`.

use std::fs::File;
use std::io::{self, ErrorKind};
use std::path::Path;

use nix::fcntl::{Flock, FlockArg};

/// Lock the worktree directory against another cleanup of it, in this process or in a `disk-sweep` one. `None` when
/// the worktree is gone, before the call or while it waited. The drop of the lock unlocks the directory at once, also
/// while a child that another thread has just forked still holds a copy of the descriptor.
pub(super) async fn lock_worktree(wt_path: &Path) -> io::Result<Option<Flock<File>>> {
  let path = wt_path.to_path_buf();
  tokio::task::spawn_blocking(move || {
    let directory = match File::open(&path) {
      Ok(directory) => directory,
      Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
      Err(error) => return Err(error),
    };
    let directory = Flock::lock(directory, FlockArg::LockExclusive)
      .map_err(|(_, errno)| io::Error::from(errno))?;
    Ok(path.exists().then_some(directory))
  })
  .await
  .expect("worktree lock task completes")
}
