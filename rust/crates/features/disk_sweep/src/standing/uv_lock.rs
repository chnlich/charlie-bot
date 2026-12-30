//! The uv cache lock. `uv cache prune` and `uv cache clean` take the cache's `.lock` exclusively, and a running `uv` takes
//! it shared, so a long-running `uv run` holds it for as long as it runs. The `rebuildable` class never waits for the
//! lock. It names the holders of a locked cache and skips the cache for the run. A removal takes the lock exclusively
//! without waiting, and reads the link counts of what it removes again under it.

use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use anyhow::{Context, Result, bail};
use nix::errno::Errno;
use nix::fcntl::{Flock, FlockArg};
use walkdir::WalkDir;

use super::age::{self, Step, is_gone};

/// The lock file uv keeps in its cache directory. It is uv's lock, never a cache file, so no class selects it.
pub(super) const LOCK_FILE_NAME: &str = ".lock";
/// The kernel's table of file locks. Each line names a lock's holder pid and the locked file's `major:minor:inode`.
const LOCK_TABLE: &str = "/proc/locks";
/// The size of one read of the lock table: larger than a page, the most the kernel returns for one read. Each read
/// starts again at a row number, so a lock released between two reads moves the later rows up and one of them is
/// missed. `fs::read_to_string` starts with reads of a few bytes, and misses rows of locks that are held.
const LOCK_TABLE_READ_BYTES: usize = 64 * 1024;

/// An exclusive hold of a uv cache's lock. Its drop unlocks the file. A close alone would not release the lock while a
/// child that another thread has forked still holds a copy of the descriptor.
pub(super) struct Hold {
  _file: Flock<File>,
}

/// What the cache lock allows for one unlinked entry of the cache.
pub(super) enum Admit {
  /// The lock is held exclusively and no file of the entry has a second link: the entry may be removed while the hold
  /// lives.
  Admitted(Hold),
  /// Another process holds the cache's lock.
  LockHeld,
  /// A file of the entry has a second hard link, as an environment makes it.
  Linked,
  /// The entry is gone.
  Gone,
  /// A part of the entry cannot be read, so its link counts are unknown.
  Unreadable,
}

/// Takes the lock of the uv cache `cache_root` exclusively without waiting, then reads the link counts of `path` under it.
/// The symbolic links that reach `path` are not read again: `uv` creates a link only to what it has just written.
/// The lock file is created when it is absent, as uv creates it.
pub(super) fn admit(cache_root: &Path, path: &Path) -> Result<Admit> {
  let lock_path = cache_root.join(LOCK_FILE_NAME);
  let file = OpenOptions::new()
    .write(true)
    .create(true)
    .truncate(false)
    .open(&lock_path)
    .with_context(|| format!("opening the uv cache lock {}", lock_path.display()))?;
  let hold = match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
    Ok(file) => Hold { _file: file },
    Err((_, Errno::EWOULDBLOCK)) => return Ok(Admit::LockHeld),
    Err((_, errno)) => {
      return Err(errno).with_context(|| format!("locking {}", lock_path.display()));
    }
  };
  Ok(match has_second_link(path)? {
    Step::Read(false) => Admit::Admitted(hold),
    Step::Read(true) => Admit::Linked,
    Step::Gone => Admit::Gone,
    Step::Unreadable => Admit::Unreadable,
  })
}

/// Whether a file at or under `path` has a second hard link. `Gone` when nothing is at `path`, and `Unreadable` when
/// an entry that could not be read may be that file. Symbolic links are not followed. A directory's own link count
/// counts its subdirectories, so it is not read.
pub(super) fn has_second_link(path: &Path) -> Result<Step<bool>> {
  match fs::symlink_metadata(path) {
    Ok(metadata) if !metadata.is_dir() => return Ok(Step::Read(metadata.nlink() > 1)),
    Ok(_) => {}
    Err(error) if is_gone(&error) => return Ok(Step::Gone),
    Err(error) if age::is_unreadable(&error) => return Ok(Step::Unreadable),
    Err(error) => return Err(error).with_context(|| format!("inspecting {}", path.display())),
  }
  let mut unreadable = false;
  for entry in WalkDir::new(path).min_depth(1) {
    let metadata = match age::walked(entry)? {
      Step::Read(entry) => age::own_metadata(&entry)?,
      Step::Gone => Step::Gone,
      Step::Unreadable => Step::Unreadable,
    };
    match metadata {
      Step::Read(metadata) if !metadata.is_dir() && metadata.nlink() > 1 => {
        return Ok(Step::Read(true));
      }
      Step::Read(_) | Step::Gone => {}
      Step::Unreadable => unreadable = true,
    }
  }
  Ok(if unreadable { Step::Unreadable } else { Step::Read(false) })
}

/// The pids that hold the lock of the uv cache `cache_root`, read from the kernel's lock table. The list is empty when the
/// cache has no lock file or no process holds its lock. The read takes no lock.
pub(super) fn holders(cache_root: &Path) -> Result<Vec<u32>> {
  let lock_path = cache_root.join(LOCK_FILE_NAME);
  let metadata = match fs::metadata(&lock_path) {
    Ok(metadata) => metadata,
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
    Err(error) => return Err(error).with_context(|| format!("inspecting {}", lock_path.display())),
  };
  let table = lock_table().with_context(|| format!("reading {LOCK_TABLE}"))?;
  let (major, minor) = dev_numbers(metadata.dev());
  let wanted = (major, minor, metadata.ino());
  let mut pids = Vec::new();
  for line in table.lines() {
    if let Some(pid) = holder_of(line, wanted)? {
      pids.push(pid);
    }
  }
  Ok(pids)
}

/// The text of the kernel's lock table, in reads of `LOCK_TABLE_READ_BYTES`.
fn lock_table() -> io::Result<String> {
  let mut file = File::open(LOCK_TABLE)?;
  let mut table = Vec::new();
  let mut chunk = vec![0; LOCK_TABLE_READ_BYTES];
  loop {
    match file.read(&mut chunk)? {
      0 => break,
      read => table.extend_from_slice(&chunk[..read]),
    }
  }
  String::from_utf8(table).map_err(|error| io::Error::new(ErrorKind::InvalidData, error))
}

/// The holder pid of a `FLOCK` line of the lock table whose locked file is `wanted`, or `None` for any other line.
fn holder_of(line: &str, wanted: (u64, u64, u64)) -> Result<Option<u32>> {
  // A lock line reads `<n>: FLOCK ADVISORY READ|WRITE <pid> <major:minor:inode> <start> <end>`.
  let fields: Vec<&str> = line.split_whitespace().collect();
  let [_, "FLOCK", _, _, pid, locked, ..] = fields.as_slice() else {
    return Ok(None);
  };
  if parse_locked(locked, line)? != wanted {
    return Ok(None);
  }
  let pid = pid.parse().with_context(|| format!("reading the holder pid in {line:?}"))?;
  Ok(Some(pid))
}

/// The `major:minor:inode` of a locked file as `/proc/locks` prints it: the major and the minor in hex, the inode in
/// decimal. A device such as 259:1 prints as `103:01`.
fn parse_locked(locked: &str, line: &str) -> Result<(u64, u64, u64)> {
  let parts: Vec<&str> = locked.split(':').collect();
  let [major, minor, inode] = parts.as_slice() else {
    bail!("reading the locked file in {line:?}");
  };
  let major =
    u64::from_str_radix(major, 16).with_context(|| format!("reading the major in {line:?}"))?;
  let minor =
    u64::from_str_radix(minor, 16).with_context(|| format!("reading the minor in {line:?}"))?;
  let inode = inode.parse().with_context(|| format!("reading the inode in {line:?}"))?;
  Ok((major, minor, inode))
}

/// The major and minor numbers of a device, decoded from its `st_dev` as glibc encodes it.
fn dev_numbers(dev: u64) -> (u64, u64) {
  let major = ((dev >> 8) & 0xfff) | ((dev >> 32) & !0xfff);
  let minor = (dev & 0xff) | ((dev >> 12) & !0xff);
  (major, minor)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn test_a_lock_line_names_its_holder_by_the_hex_major_and_minor_of_the_device() {
    // Device 259:1 (`st_dev` 0x10301) prints as `103:01` in /proc/locks, and the lock's inode is decimal.
    let wanted = (259, 1, 4488195);
    let line = "3: FLOCK  ADVISORY  READ 921 103:01:4488195 0 EOF";
    assert_eq!(holder_of(line, wanted).unwrap(), Some(921));
    assert_eq!(dev_numbers(0x10301), (259, 1));
  }

  #[test]
  fn test_a_lock_line_of_another_file_or_a_waiter_or_a_posix_lock_names_no_holder() {
    let wanted = (259, 1, 4488195);
    let other_file = "4: FLOCK  ADVISORY  WRITE 77 103:01:1660905 0 EOF";
    let waiter = "5: -> FLOCK  ADVISORY  WRITE 78 103:01:4488195 0 EOF";
    let posix = "6: POSIX  ADVISORY  WRITE 79 103:01:4488195 0 EOF";
    for line in [other_file, waiter, posix] {
      assert_eq!(holder_of(line, wanted).unwrap(), None, "{line}");
    }
  }

  #[test]
  fn test_a_device_with_a_letter_in_its_hex_major_is_read() {
    // Device 253:0 prints its major as `fd`, which a decimal parse would refuse.
    let wanted = (253, 0, 12);
    let line = "7: FLOCK  ADVISORY  WRITE 88 fd:00:12 0 EOF";
    assert_eq!(holder_of(line, wanted).unwrap(), Some(88));
  }
}
