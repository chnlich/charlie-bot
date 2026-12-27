//! Worktree directory lock shared between task cleanup and `disk-sweep`.

use std::path::Path;

/// Lock the worktree directory against another cleanup of it, in this process or in a `disk-sweep` one. `None` when
/// the worktree is gone, before the call or while it waited.
pub(super) async fn lock_worktree(wt_path: &Path) -> std::io::Result<Option<std::fs::File>> {
  let path = wt_path.to_path_buf();
  tokio::task::spawn_blocking(move || {
    let directory = match std::fs::File::open(&path) {
      Ok(directory) => directory,
      Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
      Err(error) => return Err(error),
    };
    directory.lock()?;
    Ok(path.exists().then_some(directory))
  })
  .await
  .expect("worktree lock task completes")
}
