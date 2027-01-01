//! Cleanup of idle selected-integration compile output. A full compile that lacks disk space may remove
//! `<slot>/rust/target` of an unused landing slot, because that output is only a cache: the next run rebuilds it.
//! The slot's own lock decides that it is unused, and this module removes no other path.

use std::fs::{self, DirEntry, OpenOptions, TryLockError};
use std::io::{self, ErrorKind};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use charliebot_core::compile_queue;
use charliebot_core::home::state_dir;

/// The state directory name of every repository's selected-integration slot pool.
pub(crate) const POOL_DIR_NAME: &str = "selected-integration";

/// The root under which every repository's selected-integration slot pool lives.
pub fn selected_integration_root(home: &Path) -> PathBuf {
  state_dir(home).join(POOL_DIR_NAME)
}

/// Clears idle slot targets under the profile home until `enough` reports that the free space suffices. The return is
/// the number of `rust/target` directories removed.
pub fn clear_idle_compile_slots(
  home: &Path,
  build: &Path,
  enough: impl FnMut() -> io::Result<bool>,
) -> io::Result<usize> {
  clear_idle_slots_in(&selected_integration_root(home), build, enough)
}

/// Clears idle slot targets on the build's file system. A slot whose lock is held keeps every file. The walk
/// never follows a symbolic link, so a linked `rust` or `target` is left untouched together with its target.
pub fn clear_idle_slots_in(
  root: &Path,
  build: &Path,
  mut enough: impl FnMut() -> io::Result<bool>,
) -> io::Result<usize> {
  let Some(device) = build_device(build) else { return Ok(0) };
  let mut removed = 0;
  if root.is_symlink() || !root.is_dir() {
    return Ok(0);
  }
  for repo in sorted_entries(root)? {
    if !repo.file_type()?.is_dir() {
      continue;
    }
    for slot in sorted_entries(&repo.path())? {
      if !is_compile_slot(&slot.path()) || !slot.file_type()?.is_dir() {
        continue;
      }
      if clear_slot(&slot.path(), device)? {
        removed += 1;
        if enough()? {
          return Ok(removed);
        }
      }
    }
  }
  Ok(removed)
}

/// A new target inherits its nearest existing directory's device. A broken link or an
/// unreadable directory leaves the device unknown, so cleanup skips every slot.
fn build_device(build: &Path) -> Option<u64> {
  for path in build.ancestors() {
    match fs::symlink_metadata(path) {
      Err(error) if error.kind() == ErrorKind::NotFound => continue,
      Err(_) => return None,
      Ok(_) => {
        let metadata = fs::metadata(path).ok()?;
        return metadata.is_dir().then(|| metadata.dev());
      }
    }
  }
  None
}

/// The entries of `dir` in name order, so the cleanup is deterministic.
fn sorted_entries(dir: &Path) -> io::Result<Vec<DirEntry>> {
  let mut entries = fs::read_dir(dir)?.collect::<Result<Vec<_>, _>>()?;
  entries.sort_by_key(|entry| entry.file_name());
  Ok(entries)
}

/// Whether `path` is one `head-slot-N` or `base-slot-N` directory name.
fn is_compile_slot(path: &Path) -> bool {
  let Some(name) = path.file_name().and_then(|name| name.to_str()) else { return false };
  ["head-slot-", "base-slot-"].iter().any(|prefix| {
    name
      .strip_prefix(prefix)
      .is_some_and(|number| !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()))
  })
}

/// Removes `slot/rust/target` when the slot lock is free. The return is false for a held lock, a missing target, and
/// every linked or otherwise unexpected shape; none of those cases deletes anything.
fn clear_slot(slot: &Path, device: u64) -> io::Result<bool> {
  let lock_path = lock_file(slot);
  let lock = match OpenOptions::new()
    .create(true)
    .read(true)
    .write(true)
    .truncate(false)
    .mode(0o600)
    .custom_flags(libc::O_NOFOLLOW)
    .open(lock_path)
  {
    Ok(file) => file,
    Err(error) if error.raw_os_error() == Some(libc::ELOOP) => return Ok(false),
    Err(error) => return Err(error),
  };
  match lock.try_lock() {
    Ok(()) => {}
    Err(TryLockError::WouldBlock) => return Ok(false),
    Err(TryLockError::Error(error)) => return Err(error),
  }
  let rust = compile_queue::cargo_workspace(slot);
  let target = compile_queue::cargo_target(slot);
  for path in [&rust, &target] {
    let metadata = match fs::symlink_metadata(path) {
      Ok(metadata) => metadata,
      Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
      Err(error) => return Err(error),
    };
    if !metadata.is_dir() || (path == &target && metadata.dev() != device) {
      return Ok(false);
    }
  }
  // A cooperating writer holds the slot lock, but a path can still have been swapped by hand. The canonical form must
  // stay inside the slot before the recursive removal starts.
  let slot = fs::canonicalize(slot)?;
  let target_inside = fs::canonicalize(&target)?;
  if !target_inside.starts_with(&slot) {
    return Ok(false);
  }
  fs::remove_dir_all(&target)?;
  Ok(true)
}

/// The lock path of `slot`: `head-slot-0.lock`, beside the tree it guards.
fn lock_file(slot: &Path) -> PathBuf {
  let name = slot.file_name().expect("a slot path has a name").to_string_lossy();
  slot.with_file_name(format!("{name}.lock"))
}

#[cfg(test)]
mod tests {
  use std::fs::File;
  use std::os::unix::fs::symlink;

  use super::*;

  fn slot(root: &Path, repo: &str, name: &str) -> PathBuf {
    let slot = root.join(repo).join(name);
    fs::create_dir_all(slot.join("rust").join("target").join("debug"))
      .expect("the slot target is created");
    fs::write(slot.join("rust").join("target").join("build-output"), "output")
      .expect("output is written");
    fs::write(slot.join("rust").join("source.rs"), "source").expect("a source file is written");
    slot
  }

  #[test]
  fn an_idle_slot_loses_only_rust_target_and_cleanup_stops_when_space_suffices() {
    let directory = tempfile::tempdir().expect("the test directory is created");
    let root = directory.path().join("selected-integration");
    let first = slot(&root, "repo", "base-slot-0");
    let second = slot(&root, "repo", "head-slot-0");
    let mut checks = 0;
    let removed = clear_idle_slots_in(&root, directory.path(), || {
      checks += 1;
      Ok(true)
    })
    .expect("the cleanup runs");

    assert_eq!(removed, 1);
    assert_eq!(checks, 1, "the cleanup stops as soon as space suffices");
    assert!(!first.join("rust").join("target").exists(), "the first target is removed");
    assert!(first.join("rust").join("source.rs").exists(), "the slot's sources stay");
    assert!(second.join("rust").join("target").exists(), "the next slot is not touched");
  }

  #[test]
  fn cleanup_requires_a_known_matching_build_device() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("pool");
    let first = slot(&root, "repo", "base-slot-0");
    let second = slot(&root, "repo", "head-slot-0");
    let broken = directory.path().join("broken");
    symlink(directory.path().join("missing"), &broken).unwrap();
    for build in [Path::new("/proc"), &broken] {
      assert_eq!(clear_idle_slots_in(&root, build, || Ok(false)).unwrap(), 0);
      for tree in [&first, &second] {
        assert!(tree.join("rust/target/build-output").exists());
      }
    }
    let build = directory.path().join("new/target");
    assert_eq!(clear_idle_slots_in(&root, &build, || Ok(false)).unwrap(), 2);
  }

  #[test]
  fn a_slot_whose_lock_is_held_keeps_every_file() {
    let directory = tempfile::tempdir().expect("the test directory is created");
    let root = directory.path().join("selected-integration");
    let slot = slot(&root, "repo", "head-slot-0");
    let lock_path = lock_file(&slot);
    let lock = File::create(&lock_path).expect("the lock file is created");
    lock.try_lock().expect("the test holds the slot lock");

    let removed =
      clear_idle_slots_in(&root, directory.path(), || Ok(false)).expect("the cleanup runs");

    assert_eq!(removed, 0);
    assert!(slot.join("rust").join("target").join("build-output").exists());
  }

  #[test]
  fn cleanup_skips_a_linked_pool_or_slot_lock() {
    let directory = tempfile::tempdir().unwrap();
    let pool = directory.path().join("pool");
    let tree = slot(&pool, "repo", "head-slot-0");
    let link = directory.path().join("selected-integration");
    symlink(&pool, &link).unwrap();
    assert_eq!(clear_idle_slots_in(&link, directory.path(), || Ok(false)).unwrap(), 0);
    let outside = directory.path().join("outside");
    symlink(&outside, lock_file(&tree)).unwrap();
    assert_eq!(clear_idle_slots_in(&pool, directory.path(), || Ok(false)).unwrap(), 0);
    assert!(!outside.exists());
    assert!(tree.join("rust/target/build-output").exists());
  }

  #[test]
  fn a_symbolic_link_and_its_target_keep_every_file() {
    let directory = tempfile::tempdir().expect("the test directory is created");
    let root = directory.path().join("selected-integration");
    let slot = root.join("repo").join("head-slot-0");
    fs::create_dir_all(slot.join("rust")).expect("the slot rust directory is created");
    let outside = directory.path().join("outside-target");
    fs::create_dir_all(&outside).expect("the outside directory is created");
    fs::write(outside.join("keep"), "keep").expect("the outside file is written");
    symlink(&outside, slot.join("rust").join("target")).expect("the target link is created");
    let worktree = root.join("repo").join("task-worktree");
    fs::create_dir_all(worktree.join("rust").join("target"))
      .expect("the task worktree target is created");
    fs::write(worktree.join("rust").join("target").join("keep"), "keep")
      .expect("the task worktree file is written");

    let removed =
      clear_idle_slots_in(&root, directory.path(), || Ok(false)).expect("the cleanup runs");

    assert_eq!(removed, 0);
    assert_eq!(fs::read(outside.join("keep")).expect("the outside file stays"), b"keep");
    assert!(slot.join("rust").join("target").is_symlink(), "the link itself stays");
    assert_eq!(
      fs::read(worktree.join("rust").join("target").join("keep"))
        .expect("the task worktree file stays"),
      b"keep"
    );
  }
}
