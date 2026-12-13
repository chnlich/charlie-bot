//! The working directory of a one-shot model call: a new empty temporary directory. The model process starts there, so
//! it reads no rule file of the caller's directory, such as a session directory's CLAUDE.md or AGENTS.md.

use std::io;

use charliebot_core::tempdir::{TempDir, mkdtemp};

/// A new empty directory for one one-shot call. It is removed when the guard drops, after the call's process has ended.
pub fn one_shot_dir() -> io::Result<TempDir> {
  mkdtemp("charliebot-oneshot-")
}

#[cfg(test)]
mod tests {
  use super::one_shot_dir;

  #[test]
  fn one_shot_dir_is_empty_and_removed_on_drop() {
    let dir = one_shot_dir().expect("a one-shot directory");
    assert_eq!(std::fs::read_dir(dir.path()).expect("the directory reads").count(), 0);
    let path = dir.path().to_path_buf();
    drop(dir);
    assert!(!path.exists(), "the one-shot directory survived its drop: {}", path.display());
  }
}
