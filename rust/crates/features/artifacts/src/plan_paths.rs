//! Shared path handling for per-session plan artifacts.

use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Component, Path, PathBuf};

use charliebot_core::{paths, posix_path};
use charliebot_store::layout::ARTIFACTS_DIR_NAME;

/// Whether a path exists. A missing path, or one whose parent is not a directory, is absent. Any other failure to
/// stat the path is an error.
pub fn exists(path: &Path) -> io::Result<bool> {
  match fs::metadata(path) {
    Ok(_) => Ok(true),
    Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
      Ok(false)
    }
    Err(error) if error.raw_os_error() == Some(libc::ELOOP) => Ok(false),
    Err(error) => Err(error),
  }
}

/// A plan artifact's resolved path and its in-session relative path, the relative path being `None` when the
/// artifact resolves outside the session.
pub fn resolve_plan_file(session_dir: &Path, file: &str) -> (PathBuf, Option<PathBuf>) {
  let resolved_session_dir = paths::realpath(session_dir);
  let candidate = paths::realpath(&resolved_session_dir.join(file));
  let relative = candidate.strip_prefix(&resolved_session_dir).ok().map(Path::to_path_buf);
  (candidate, relative)
}

/// The resolved path and the bytes of the session file `file`: it must resolve inside the session directory, exist and
/// be non-empty. The error is the refusal, which calls the file `name`.
pub fn read_session_file(
  session_dir: &Path,
  file: &str,
  name: &str,
) -> Result<(PathBuf, Vec<u8>), String> {
  let (path, relative) = resolve_plan_file(session_dir, &posix_path::normpath(file));
  if relative.is_none() {
    return Err(format!("{name} resolves outside the session directory"));
  }
  match fs::read(&path) {
    Ok(bytes) if bytes.is_empty() => Err(format!("{name} is empty")),
    Ok(bytes) => Ok((path, bytes)),
    Err(error) if error.kind() == ErrorKind::NotFound => {
      Err(format!("{name} not found inside the session directory"))
    }
    Err(error) => Err(format!("read {file}: {error}")),
  }
}

/// A child-relative path for an artifact outside the parent session. It is the path below the sessions directory
/// minus its session id, or `artifacts/<name>` when the artifact is not under a session.
pub fn fallback_relative_path(session_dir: &Path, candidate: &Path) -> PathBuf {
  let sessions_dir = paths::realpath(session_dir);
  let sessions_dir = sessions_dir.parent().expect("a session directory has a parent");
  if let Ok(under_sessions) = candidate.strip_prefix(sessions_dir) {
    let parts: Vec<Component<'_>> = under_sessions.components().collect();
    if parts.len() > 1 {
      return parts[1..].iter().collect();
    }
  }
  Path::new(ARTIFACTS_DIR_NAME).join(candidate.file_name().unwrap_or_default())
}

#[cfg(test)]
mod tests {
  use std::os::unix::fs::symlink;

  use super::*;

  #[test]
  fn a_symlink_loop_is_absent_like_pathlib_exists() {
    let dir = tempfile::tempdir().expect("a temporary directory is available");
    let loop_path = dir.path().join("loop");
    symlink(&loop_path, &loop_path).expect("the symlink loop is created");
    assert!(!exists(&loop_path).expect("Path.exists treats a symlink loop as absent"));
  }
}
