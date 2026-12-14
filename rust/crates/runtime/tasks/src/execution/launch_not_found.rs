//! The launch's record of a run whose session cannot be read when it launches.

use std::path::Path;
use std::time::Instant;

use charliebot_store::Store;

/// Log the state on disk of the session a launch found missing: the metadata path, the session directory's and the
/// metadata file's state (or the OS error that reading gave), and the milliseconds since the session was created.
/// The caller still returns the error, so the run fails as before. The log retries nothing and waits for nothing.
pub(super) fn log_session_not_found(
  store: &Store,
  session_id: &str,
  run_id: &str,
  created_at: Option<Instant>,
  error: &anyhow::Error,
) {
  let metadata_path = store.metadata_path(session_id);
  tracing::error!(
    target: "charliebot_tasks",
    session_id,
    run_id,
    metadata_path = %metadata_path.display(),
    session_dir = %describe(&store.session_dir(session_id)),
    metadata_file = %describe(&metadata_path),
    elapsed_ms_since_create = ?created_at.map(|created| created.elapsed().as_millis()),
    error = %error,
    "launch_session_not_found"
  );
}

/// The state of `path` as the launch sees it: a directory, a file with its size, or the reason the stat failed.
fn describe(path: &Path) -> String {
  match std::fs::metadata(path) {
    Ok(metadata) if metadata.is_dir() => "directory present".to_string(),
    Ok(metadata) => format!("file present, {} bytes", metadata.len()),
    Err(error) => format!("stat failed: {error}"),
  }
}
