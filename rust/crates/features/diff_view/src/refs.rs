//! The stat-only signatures of a repository's state: the ref-state signature that
//! keys the branch memo, and the `.gitattributes` signature that keys the manifest memo.

use std::fs::Metadata;
use std::io::{self, ErrorKind};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use charliebot_core::git::GIT_DIR_NAME;
use charliebot_core::git_dirs::{common_dir_of, git_dir_at};
use charliebot_core::paths;
use walkdir::WalkDir;

/// `(mtime_ns, size)` of one file. The nanosecond clock and a pair of seconds and nanoseconds compare
/// the same way.
pub(crate) type FileStamp = (i64, i64, u64);

/// Every file and directory that feeds ref resolution, sorted by path.
pub(crate) type Signature = Vec<(String, FileStamp)>;

/// The stamp of `<repo>/.gitattributes`, or `None` when the file is absent.
pub(crate) fn attributes_signature(repo: &Path) -> io::Result<Option<FileStamp>> {
  match std::fs::metadata(repo.join(".gitattributes")) {
    Ok(metadata) => Ok(Some(stamp(&metadata))),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
    Err(error) => Err(error),
  }
}

/// The git dir's top-level files, `packed-refs`, `shallow`, `info/grafts`, the shared refs tree
/// (its directories), and, in a linked worktree, the worktree's own refs tree.
pub(crate) fn signature(repo: &Path) -> io::Result<Signature> {
  let (git_dir, common_dir) = git_dirs(repo)?;
  let mut sig = Vec::new();
  for entry in std::fs::read_dir(&git_dir)? {
    let entry = entry?;
    if !entry.file_type().is_ok_and(|kind| kind.is_file()) {
      continue;
    }
    // A ref deleted between the listing and the stat drops from the signature. The next walk sees the same absence.
    let Ok(metadata) = std::fs::symlink_metadata(entry.path()) else {
      continue;
    };
    sig.push((paths::display(&entry.path()), stamp(&metadata)));
  }
  for name in ["packed-refs", "shallow"] {
    stat_or_skip(&common_dir.join(name), &mut sig);
  }
  stat_or_skip(&common_dir.join("info").join("grafts"), &mut sig);
  walk_refs_dirs(&common_dir.join("refs"), &mut sig);
  if git_dir != common_dir {
    walk_refs_dirs(&git_dir.join("refs"), &mut sig);
  }
  sig.sort();
  Ok(sig)
}

/// The git dir and the common dir of the checkout at `repo`, in canonical form.
fn git_dirs(repo: &Path) -> io::Result<(PathBuf, PathBuf)> {
  let git_dir = git_dir_at(repo)?.unwrap_or_else(|| repo.join(GIT_DIR_NAME));
  let common_dir = match common_dir_of(&git_dir) {
    Err(error) if error.kind() == ErrorKind::InvalidData => return Err(error),
    // The signature's directory listing reports a git dir that cannot be read.
    found => found.unwrap_or_else(|_| git_dir.clone()),
  };
  Ok((paths::realpath(&git_dir), paths::realpath(&common_dir)))
}

/// The signature entry for `path` when it exists. `stat` follows symbolic links.
fn stat_or_skip(path: &Path, sig: &mut Signature) {
  if let Ok(metadata) = std::fs::metadata(path) {
    sig.push((paths::display(path), stamp(&metadata)));
  }
}

/// The signature entries for `root` and every directory under it. Git publishes each ref by renaming a lockfile into
/// its directory, which moves that directory's own stamp, so the directories carry every ref change.
fn walk_refs_dirs(root: &Path, sig: &mut Signature) {
  for entry in WalkDir::new(root) {
    let Ok(entry) = entry else {
      continue;
    };
    if !entry.file_type().is_dir() {
      continue;
    }
    let Ok(metadata) = entry.metadata() else {
      continue;
    };
    sig.push((paths::display(entry.path()), stamp(&metadata)));
  }
}

fn stamp(metadata: &Metadata) -> FileStamp {
  (metadata.mtime(), metadata.mtime_nsec(), metadata.size())
}
