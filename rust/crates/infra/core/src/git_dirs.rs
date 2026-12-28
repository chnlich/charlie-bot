//! Where a repository keeps its git files, read from disk without running git: the `.git` entry of a checkout, the
//! `gitdir: ` pointer of a linked worktree and the `commondir` link to the directory its worktrees share.

use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use crate::git::GIT_DIR_NAME;

/// The git directory of the repository whose top is `dir`: its `.git` directory, the directory that its `.git` file
/// names, or `dir` itself when it is a bare repository. `None` when `dir` is the top of no repository.
pub fn git_dir_at(dir: &Path) -> io::Result<Option<PathBuf>> {
  let dot_git = dir.join(GIT_DIR_NAME);
  if dot_git.is_dir() {
    return Ok(Some(dot_git));
  }
  if dot_git.is_file() {
    return linked_git_dir(&dot_git).map(Some);
  }
  Ok((dir.join("HEAD").is_file() && dir.join("objects").is_dir()).then(|| dir.to_path_buf()))
}

/// The directory that the `.git` file at `dot_git` points to; a relative pointer starts at the file's directory.
pub fn linked_git_dir(dot_git: &Path) -> io::Result<PathBuf> {
  let text = fs::read_to_string(dot_git)?;
  let named = text.strip_prefix("gitdir: ").ok_or_else(|| {
    io::Error::new(ErrorKind::InvalidData, format!("{} names no gitdir", dot_git.display()))
  })?;
  let base = dot_git.parent().unwrap_or_else(|| Path::new(""));
  Ok(base.join(named.trim_end_matches(['\n', '\r'])))
}

/// The common directory of `git_dir`: the one its `commondir` link names, or `git_dir` itself when it has no link.
pub fn common_dir_of(git_dir: &Path) -> io::Result<PathBuf> {
  match fs::read_to_string(git_dir.join("commondir")) {
    Ok(text) => Ok(git_dir.join(text.trim_end_matches(['\n', '\r']))),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(git_dir.to_path_buf()),
    Err(error) => Err(error),
  }
}
