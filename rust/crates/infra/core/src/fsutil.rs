//! Atomic file publication, the synced line append, the exclusive file lock, and the read-only mapping that the log
//! walkers scan backward.

use std::fmt::{Debug, Formatter};
use std::fs::{File, OpenOptions, Permissions};
use std::io::{self, BufWriter, ErrorKind, IntoInnerError, Read, Seek, SeekFrom, Write};
use std::num::NonZeroU64;
use std::ops::Deref;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::panic::Location;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use memmap2::Mmap;
use nix::fcntl::{Flock, FlockArg};
use nix::unistd::SysconfVar;
use uuid::Uuid;

use crate::control_hold::{self, check_disk_wait, check_disk_wait_at};
pub use crate::replace::SyncObserver;
use crate::replace::{self, remove_sibling, write_step};
#[cfg(feature = "test-support")]
pub use crate::replace::{
  background_syncs, clear_synced_write_steps, exchanged_replacements, hold_background_syncs,
  refuse_exchange, replaced_file_syncs, skip_merge_wait, synced_write_steps,
  wait_for_background_syncs,
};
pub use crate::replace::{
  is_sibling_name, read_json_replaced, sibling_target_name, stop_background_syncs,
};

/// A sibling of `target` that a caller fills ahead of the swap. [`StagedFile::publish`] renames it over the target;
/// dropped unpublished, it is removed. It serves a writer that prepares a large file before it takes its locks.
pub struct StagedFile {
  pub file: File,
  temporary: PathBuf,
  target: PathBuf,
}

impl StagedFile {
  pub fn create(target: &Path) -> std::io::Result<Self> {
    let temporary = sibling_of(target);
    let file = File::create(&temporary)?;
    Ok(Self { file, temporary, target: target.to_path_buf() })
  }

  #[track_caller]
  pub fn publish(&mut self) -> std::io::Result<()> {
    control_hold::rename(&self.temporary, &self.target, Location::caller())
  }
}

impl Drop for StagedFile {
  fn drop(&mut self) {
    // A published sibling is gone, which this takes as done.
    remove_sibling(&self.temporary);
  }
}

/// `path` written with `text` through a uniquely named sibling `.<name>.<uuid hex>.tmp`, swapped in by one rename
/// step. A reader then sees the old content or the new, never a partial write. The sibling is removed when any step
/// before the swap fails.
///
/// The call does not wait for the disk. An existing target is exchanged with the sibling, and a background thread syncs
/// the new content and only then deletes the old one (`crate::replace`). Until that sync a power loss can leave the
/// target empty, cut short or zero-filled, so a file written here is read through [`read_json_replaced`], or its
/// loss costs nothing. A file with another reader takes [`atomic_write_text_renamed`].
#[track_caller]
pub fn atomic_write_text(path: &Path, text: &str) -> std::io::Result<()> {
  atomic_write_text_observed(path, text, None)
}

/// [`atomic_write_text`] that tells `observer` once the background sync of the file has returned.
#[track_caller]
pub fn atomic_write_text_observed(
  path: &Path,
  text: &str,
  observer: Option<SyncObserver>,
) -> std::io::Result<()> {
  let waits_at = Location::caller();
  let temporary = sibling_of(path);
  let result = (|| {
    let mut file = File::create(&temporary)?;
    file.write_all(text.as_bytes())?;
    write_step("written");
    replace::swap_in(&temporary, path, file, waits_at, observer)
  })();
  if result.is_err() {
    remove_sibling(&temporary);
  }
  result
}

/// [`atomic_write_text`] with a plain rename onto the target, which ext4 answers by starting the new data's flush
/// (auto_da_alloc). The rename of a busy disk can take close to a second, so a caller that holds a lock that others
/// wait on uses [`atomic_write_text`].
#[track_caller]
pub fn atomic_write_text_renamed(path: &Path, text: &str) -> std::io::Result<()> {
  write_sibling_then_rename(path, text, false)
}

/// [`atomic_write_text`] with an fsync of the sibling before a plain rename. A rename over a fresh file does not force
/// its data to disk on ext4 (auto_da_alloc covers only a rename that replaces an existing file). The file can therefore
/// read back empty after a power loss unless the sync comes first.
#[track_caller]
pub fn atomic_write_text_synced(path: &Path, text: &str) -> std::io::Result<()> {
  write_sibling_then_rename(path, text, true)
}

/// A new sibling name for a write of `path`. The UUID starts with the time, so names order by creation.
fn sibling_of(path: &Path) -> PathBuf {
  let name = path.file_name().expect("an atomic write target names a file").to_string_lossy();
  path.with_file_name(format!(".{name}.{}.tmp", Uuid::now_v7().simple()))
}

#[track_caller]
fn write_sibling_then_rename(path: &Path, text: &str, sync: bool) -> std::io::Result<()> {
  // A closure has its own caller position, so the writer's is read here.
  let waits_at = Location::caller();
  let temporary = sibling_of(path);
  let result = (|| {
    let mut file = File::create(&temporary)?;
    file.write_all(text.as_bytes())?;
    if sync {
      check_disk_wait_at(waits_at);
      file.sync_all()?;
      write_step("sync");
    }
    drop(file);
    if sync {
      // The sync has reported a holder of the control lock already.
      std::fs::rename(&temporary, path)?;
      write_step("rename");
    } else {
      control_hold::rename(&temporary, path, waits_at)?;
    }
    Ok(())
  })();
  if result.is_err() {
    remove_sibling(&temporary);
  }
  result
}

/// Stream `write`'s bytes into `path` through a uniquely named sibling, swapped in by `rename` as
/// [`atomic_write_text`] does. The payload never has to exist as one buffer, and a failing `write` leaves the old
/// content and no sibling behind. The error type is the caller's, so a refusal from `write` passes through unchanged.
#[track_caller]
pub fn atomic_write_stream<E: From<std::io::Error>>(
  path: &Path,
  write: impl FnOnce(&mut BufWriter<File>) -> Result<(), E>,
) -> Result<(), E> {
  let waits_at = Location::caller();
  let temporary = sibling_of(path);
  let result: Result<(), E> = (|| {
    let mut stream = BufWriter::new(File::create(&temporary)?);
    write(&mut stream)?;
    stream.flush()?;
    drop(stream);
    control_hold::rename(&temporary, path, waits_at)?;
    Ok(())
  })();
  if result.is_err() {
    remove_sibling(&temporary);
  }
  result
}

/// [`atomic_write_stream`] swapped in as [`atomic_write_text`] does, so the call waits for no disk and a holder of the
/// control lock can make it. It takes that function's rule for readers: the file's loss after a power loss costs
/// nothing.
#[track_caller]
pub fn atomic_write_stream_exchanged<E: From<std::io::Error>>(
  path: &Path,
  write: impl FnOnce(&mut BufWriter<File>) -> Result<(), E>,
) -> Result<(), E> {
  let waits_at = Location::caller();
  let temporary = sibling_of(path);
  let result: Result<(), E> = (|| {
    let mut stream = BufWriter::new(File::create(&temporary)?);
    write(&mut stream)?;
    let file = stream.into_inner().map_err(IntoInnerError::into_error)?;
    write_step("written");
    replace::swap_in(&temporary, path, file, waits_at, None)?;
    Ok(())
  })();
  if result.is_err() {
    remove_sibling(&temporary);
  }
  result
}

/// `bytes` written to `path` with the access bits `mode`, through a uniquely named sibling that is created with `mode`,
/// fsynced, and swapped in by `rename`. The directory is fsynced after the swap, so the new file survives a power loss.
/// The sibling is removed when a step before the swap fails. Callers that hold owner-only data pass `0o600`, so the
/// file never sits at a wider mode.
#[track_caller]
pub fn atomic_write_mode(path: &Path, bytes: &[u8], mode: u32) -> std::io::Result<()> {
  let waits_at = Location::caller();
  let directory =
    path.parent().filter(|dir| !dir.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
  let temporary = sibling_of(path);
  let result = (|| {
    let mut file = OpenOptions::new().write(true).create_new(true).mode(mode).open(&temporary)?;
    file.write_all(bytes)?;
    // The creating umask can clear bits that `mode` sets, so the mode is applied to the open file.
    file.set_permissions(Permissions::from_mode(mode))?;
    check_disk_wait_at(waits_at);
    file.sync_all()?;
    drop(file);
    std::fs::rename(&temporary, path)?;
    File::open(directory)?.sync_all()
  })();
  if result.is_err() {
    remove_sibling(&temporary);
  }
  result
}

/// Build `path` with `build`, which writes the new content to the sibling it is given. The sibling is created with the
/// access bits `mode` before `build` runs, so a builder that creates or truncates it keeps `mode`: owner-only data
/// passes `0o600`. The sibling is then swapped in by `rename` as [`atomic_write_text`] does, and removed when a step
/// before the swap fails.
#[track_caller]
pub fn atomic_build_mode<E: From<std::io::Error>>(
  path: &Path,
  mode: u32,
  build: impl FnOnce(&Path) -> Result<(), E>,
) -> Result<(), E> {
  let waits_at = Location::caller();
  let temporary = sibling_of(path);
  let result: Result<(), E> = (|| {
    let file = OpenOptions::new().write(true).create_new(true).mode(mode).open(&temporary)?;
    // The creating umask can clear bits that `mode` sets, so the mode is applied to the open file.
    file.set_permissions(Permissions::from_mode(mode))?;
    drop(file);
    build(&temporary)?;
    control_hold::rename(&temporary, path, waits_at)?;
    Ok(())
  })();
  if result.is_err() {
    remove_sibling(&temporary);
  }
  result
}

/// Append `line` to `path`, creating the file with the access bits `mode` when it is absent, and sync its data before
/// the call returns. `line` is one whole record with its newline included. When the file's last byte is not a newline,
/// one newline separates the new record from the unterminated tail. Returns the bytes written, separator included.
/// The parent directory is not created here.
///
/// An append whose write or sync returns an error lands whole or not at all. An exclusive `flock` is held from the
/// length read to the end of the write, so no other appender can extend the file in between. When the write or the sync
/// fails, the file is truncated back to the length it had before the call, and the error names the file, that length
/// and the original error. A failed truncation is reported with both failures and the offset where the torn tail
/// starts. A process killed mid-write can still leave a partial line; the newline rule puts the next record on a line
/// of its own.
#[track_caller]
pub fn append_line(path: &Path, line: &[u8], mode: u32) -> std::io::Result<usize> {
  append_line_inner(path, line, mode, true)
    .map_err(|error| io::Error::new(error.kind(), format!("{}: {error}", path.display())))
}

/// [`append_line`] without the data sync: the line is written and the call returns before its data reaches the disk.
/// The caller owns durability through [`sync_data`], whose fsync covers every line written before it. A failed write
/// still rolls the file back to its pre-append length.
pub fn append_line_unsynced(path: &Path, line: &[u8], mode: u32) -> std::io::Result<usize> {
  append_line_inner(path, line, mode, false)
    .map_err(|error| io::Error::new(error.kind(), format!("{}: {error}", path.display())))
}

/// Sync the data of the file at `path` to disk. An fsync on any descriptor of the file covers every write to it,
/// including writes other processes made, so a caller that deferred its appends' syncs can confirm them all with one
/// call. The error names the file.
#[track_caller]
pub fn sync_data(path: &Path) -> std::io::Result<()> {
  check_disk_wait();
  File::open(path)
    .and_then(|file| file.sync_data())
    .map_err(|error| io::Error::new(error.kind(), format!("{}: {error}", path.display())))
}

/// Truncate the file at `path` to `len` bytes under its exclusive lock, and sync the new length. A `len` past the
/// file's end is an error, never an extension: `set_len` would fill the gap with NUL bytes.
#[track_caller]
pub fn truncate_locked(path: &Path, len: u64) -> std::io::Result<()> {
  let file = OpenOptions::new().write(true).open(path)?;
  let file =
    Flock::lock(file, FlockArg::LockExclusive).map_err(|(_, errno)| io::Error::from(errno))?;
  let current = file.metadata()?.len();
  if len > current {
    return Err(io::Error::new(
      ErrorKind::InvalidInput,
      format!("{}: truncate to {len} bytes would extend the {current}-byte file", path.display()),
    ));
  }
  file.set_len(len)?;
  check_disk_wait();
  file.sync_data()
}

#[track_caller]
fn append_line_inner(path: &Path, line: &[u8], mode: u32, sync: bool) -> std::io::Result<usize> {
  let file = OpenOptions::new().create(true).read(true).append(true).mode(mode).open(path)?;
  let mut file =
    Flock::lock(file, FlockArg::LockExclusive).map_err(|(_, errno)| io::Error::from(errno))?;
  let before = file.metadata()?.len();
  let separate_tail = if before == 0 {
    false
  } else {
    file.seek(SeekFrom::End(-1))?;
    let mut last = [0u8; 1];
    file.read_exact(&mut last)?;
    last[0] != b'\n'
  };
  let mut separated = Vec::new();
  let bytes: &[u8] = if separate_tail {
    separated.reserve_exact(line.len() + 1);
    separated.push(b'\n');
    separated.extend_from_slice(line);
    &separated
  } else {
    line
  };
  let written = file.write_all(bytes);
  if sync {
    check_disk_wait();
  }
  let synced = if sync { written.and_then(|()| file.sync_data()) } else { written };
  if let Err(error) = synced {
    return Err(roll_back_append(&file, before, error));
  }
  Ok(bytes.len())
}

/// Truncate `file` back to `before`, the length it had before the failed append, and return the error that reports
/// the append. The caller holds the file's lock, so the bytes past `before` are this append's own.
fn roll_back_append(file: &File, before: u64, error: io::Error) -> io::Error {
  let kind = error.kind();
  match file.set_len(before) {
    Ok(()) => io::Error::new(
      kind,
      format!("append failed; file rolled back to its {before} bytes: {error}"),
    ),
    Err(truncate) => io::Error::new(
      kind,
      format!(
        "append failed ({error}) and rollback to {before} bytes also failed ({truncate}); \
         a torn tail starts at byte offset {before}"
      ),
    ),
  }
}

/// The nearest directory at or above `path` that exists: the file system that a write to `path` would use. A
/// relative path with no existing ancestor lies under the working directory, which `.` names.
pub fn nearest_existing(path: &Path) -> &Path {
  path.ancestors().find(|ancestor| ancestor.exists()).unwrap_or(Path::new("."))
}

/// The bytes available to unprivileged writers on the file system that holds `path`.
pub fn free_bytes(path: &Path) -> io::Result<u64> {
  let stat = nix::sys::statvfs::statvfs(path).map_err(|error| {
    let error = io::Error::from(error);
    io::Error::new(error.kind(), format!("reading free space of {}: {error}", path.display()))
  })?;
  #[allow(clippy::useless_conversion)]
  let free = u64::from(stat.blocks_available()).saturating_mul(u64::from(stat.fragment_size()));
  Ok(free)
}

/// An exclusive advisory lock on a file, held until the guard drops.
pub struct ExclusiveLock {
  _file: Flock<File>,
}

/// Open `path`, creating it when absent, and take an exclusive `flock` on it, blocking until the lock is granted. The
/// caller holds the guard to the end of its read-modify-write, so the writers of one file run one at a time. The lock
/// belongs to the open file description, so a second call on the same path waits in this process too.
pub fn lock_exclusive(path: &Path) -> io::Result<ExclusiveLock> {
  let file = OpenOptions::new().create(true).read(true).write(true).truncate(false).open(path)?;
  let file =
    Flock::lock(file, FlockArg::LockExclusive).map_err(|(_, errno)| io::Error::from(errno))?;
  Ok(ExclusiveLock { _file: file })
}

/// The OS page size in bytes: the granularity at which a mapped-file walk faults a file in. A backward walk that
/// reads page-aligned spans therefore touches those same pages.
pub fn page_bytes() -> u64 {
  static PAGE_BYTES: OnceLock<NonZeroU64> = OnceLock::new();
  PAGE_BYTES
    .get_or_init(|| {
      let page_bytes = nix::unistd::sysconf(SysconfVar::PAGE_SIZE)
        .expect("sysconf(_SC_PAGESIZE) must succeed")
        .expect("sysconf(_SC_PAGESIZE) must report a page size");
      let page_bytes =
        u64::try_from(page_bytes).expect("sysconf(_SC_PAGESIZE) must return a positive page size");
      NonZeroU64::new(page_bytes).expect("sysconf(_SC_PAGESIZE) must return a positive page size")
    })
    .get()
}

/// The size up to which [`read_or_map_file`] reads a file instead of mapping it.
///
/// A mapping costs an `mmap`, a fault per page touched and a `munmap`, and the two calls take the process's mapping lock
/// for writing. The boot walk opens thousands of small logs from sixteen threads, so they queue on that lock. One
/// read of a file this small copies less than the mapping costs.
const READ_WHOLE_MAX_BYTES: u64 = 64 * 1024;

/// A file's bytes: read into memory up to [`READ_WHOLE_MAX_BYTES`], mapped read-only above it.
pub enum FileBytes {
  Read(Vec<u8>),
  Mapped(Mmap),
}

impl Debug for FileBytes {
  fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
    formatter.debug_struct("FileBytes").field("len", &self.len()).finish_non_exhaustive()
  }
}

impl Deref for FileBytes {
  type Target = [u8];

  fn deref(&self) -> &[u8] {
    match self {
      FileBytes::Read(bytes) => bytes,
      FileBytes::Mapped(map) => map,
    }
  }
}

/// The bytes of `path`, or `None` when the file holds no bytes (an empty mapping is invalid). A file of up to
/// [`READ_WHOLE_MAX_BYTES`] is read whole; a larger one is mapped read-only.
///
/// A backward walk over a mapped log faults the pages it crosses, while a `read` per page pays one syscall per page
/// and gets none of the kernel's readahead. On a cold copy of a large log that is the difference between seconds and
/// a minute.
///
/// The mapping is safe against the writers these readers meet because they only append. A rotated log publishes
/// through `rename` onto a new inode, and a truncating writer is not allowed here.
pub fn read_or_map_file(path: &Path) -> io::Result<Option<FileBytes>> {
  crate::read_tally::note(path);
  let mut file = File::open(path)?;
  let len = file.metadata()?.len();
  if len == 0 {
    return Ok(None);
  }
  if len <= READ_WHOLE_MAX_BYTES {
    let mut bytes =
      Vec::with_capacity(usize::try_from(len).expect("a small file's length fits in usize"));
    file.read_to_end(&mut bytes)?;
    return Ok(Some(FileBytes::Read(bytes)));
  }
  // SAFETY: the log is append-only while mapped, as the doc comment above requires; no writer truncates it in place.
  let map = unsafe { Mmap::map(&file)? };
  Ok(Some(FileBytes::Mapped(map)))
}

#[cfg(test)]
mod tests {
  use std::collections::BTreeSet;
  use std::ffi::OsStr;
  use std::process::{Child, Command, Stdio};

  use serde_json::Value;

  use super::*;

  #[test]
  fn a_held_exclusive_lock_refuses_a_second_lock_until_it_drops() {
    let directory = tempfile::tempdir().expect("the test directory is created");
    let path = directory.path().join("state.lock");
    let held = lock_exclusive(&path).expect("the first lock is granted");
    let second =
      OpenOptions::new().read(true).write(true).open(&path).expect("the lock file opens again");
    assert!(
      Flock::lock(second, FlockArg::LockExclusiveNonblock).is_err(),
      "a second non-blocking lock is refused while the first is held"
    );
    drop(held);
    lock_exclusive(&path).expect("the lock is granted once the first drops");
  }

  #[test]
  fn a_built_file_keeps_the_mode_its_sibling_was_created_with() {
    let directory = tempfile::tempdir().expect("the test directory is created");
    let path = directory.path().join("owner-only.tar");
    atomic_build_mode(&path, 0o600, |temporary| std::fs::write(temporary, b"owner data"))
      .expect("the build publishes its file");
    let mode = std::fs::metadata(&path).expect("the published file exists").permissions().mode();
    assert_eq!(mode & 0o777, 0o600, "the published file keeps the owner-only mode");
    assert_eq!(std::fs::read(&path).expect("the published file reads back"), b"owner data");
  }

  #[test]
  fn a_listing_recognises_the_sibling_a_build_leaves_behind() {
    let directory = tempfile::tempdir().expect("the test directory is created");
    let path = directory.path().join("transcript.jsonl");
    let mut sibling = None;
    let failed = atomic_build_mode(&path, 0o600, |temporary| -> std::io::Result<()> {
      sibling = temporary.file_name().map(ToOwned::to_owned);
      Err(std::io::Error::other("the build stops before its publish"))
    });
    assert!(failed.is_err(), "the failing build reports its error");
    let sibling = sibling.expect("the builder received its sibling");
    assert!(is_sibling_name(&sibling), "{sibling:?} is the sibling shape");
    assert_eq!(sibling.to_str().and_then(sibling_target_name), Some("transcript.jsonl"));
    assert!(!is_sibling_name(OsStr::new("transcript.jsonl")));
    assert!(!is_sibling_name(OsStr::new(".notes.tmp")));
  }

  #[test]
  fn append_line_adds_no_separator_to_an_empty_or_newline_terminated_file() {
    let line = b"next\n";
    for initial in [&b""[..], &b"first\n"[..]] {
      let directory = tempfile::tempdir().expect("the test directory is created");
      let path = directory.path().join("events.jsonl");
      std::fs::write(&path, initial).expect("the initial file is written");

      let written = append_line(&path, line, 0o666).expect("the line is appended");

      assert_eq!(written, line.len());
      let mut expected = initial.to_vec();
      expected.extend_from_slice(line);
      assert_eq!(std::fs::read(&path).expect("the file reads back"), expected);
    }
  }

  #[test]
  fn append_line_separates_an_unterminated_tail_and_counts_the_separator() {
    let directory = tempfile::tempdir().expect("the test directory is created");
    let path = directory.path().join("events.jsonl");
    std::fs::write(&path, b"partial\xE4\xBD").expect("the initial file is written");
    let line = b"next\n";

    let written = append_line(&path, line, 0o666).expect("the line is appended");

    assert_eq!(written, line.len() + 1);
    assert_eq!(std::fs::read(&path).expect("the file reads back"), b"partial\xE4\xBD\nnext\n");
  }

  /// This test binary, run again for the test `name` alone. A file-size limit is set inside the child, because
  /// `RLIMIT_FSIZE` applies to the whole process and must not reach the other tests of this binary.
  fn child_command(name: &str) -> Command {
    let mut command = Command::new(std::env::current_exe().expect("the test binary path is known"));
    command.args(["--exact", &format!("fsutil::tests::{name}"), "--nocapture"]);
    command
  }

  /// Make a write past the file's size limit fail with `EFBIG`, not kill the process with `SIGXFSZ`.
  fn ignore_sigxfsz() {
    // SAFETY: `signal` takes two constants and no pointer, so the call reads and writes no caller memory.
    let previous = unsafe { libc::signal(libc::SIGXFSZ, libc::SIG_IGN) };
    assert_ne!(previous, libc::SIG_ERR, "SIGXFSZ can be ignored");
  }

  /// Set the file-size limit to `bytes`, or lift it to the hard limit when `bytes` is `None`.
  fn set_file_size_limit(bytes: Option<u64>) {
    let mut current = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: `getrlimit` writes one `rlimit` into the initialized local `current`; RLIMIT_FSIZE is a valid resource.
    assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_FSIZE, &mut current) }, 0);
    let soft = bytes.unwrap_or(current.rlim_max);
    let limit = libc::rlimit { rlim_cur: soft, rlim_max: current.rlim_max };
    // SAFETY: `setrlimit` only reads the live local `limit`; a value it rejects returns -1, which the assert reports.
    assert_eq!(
      unsafe { libc::setrlimit(libc::RLIMIT_FSIZE, &limit) },
      0,
      "the file-size limit is set"
    );
  }

  #[test]
  fn a_short_append_rolls_the_file_back_to_its_pre_append_length() {
    const DIRECTORY_ENV: &str = "CHARLIEBOT_FSUTIL_ROLLBACK_DIR";
    let Some(directory) = std::env::var_os(DIRECTORY_ENV) else {
      let directory = tempfile::tempdir().expect("the test directory is created");
      let status = child_command("a_short_append_rolls_the_file_back_to_its_pre_append_length")
        .env(DIRECTORY_ENV, directory.path())
        .status()
        .expect("the child test runs");
      assert!(status.success(), "the child test failed: {status}");
      return;
    };
    let path = Path::new(&directory).join("chat_events.jsonl");
    append_line(&path, b"{\"id\":\"first\"}\n", 0o666).expect("the first record lands");
    let before = std::fs::metadata(&path).expect("the file exists").len();

    ignore_sigxfsz();
    set_file_size_limit(Some(before + 10));
    let record = format!("{{\"id\":\"second\",\"content\":\"{}\"}}\n", "x".repeat(200));
    let error = append_line(&path, record.as_bytes(), 0o666).expect_err("the short write fails");
    assert!(
      error.to_string().contains(&path.display().to_string()),
      "the error names the file: {error}"
    );
    assert_eq!(
      std::fs::metadata(&path).expect("the file exists").len(),
      before,
      "the file is back at its pre-append length"
    );

    set_file_size_limit(None);
    append_line(&path, b"{\"id\":\"third\"}\n", 0o666).expect("the next record lands whole");
    let text = std::fs::read_to_string(&path).expect("the file reads back");
    let ids: Vec<String> = text
      .lines()
      .map(|line| {
        let event: Value = serde_json::from_str(line).expect("every line is a JSON record");
        event["id"].as_str().expect("every record has an id").to_string()
      })
      .collect();
    assert_eq!(ids, ["first", "third"], "the failed record is absent and the next one is whole");
  }

  #[test]
  fn concurrent_appends_leave_whole_lines_and_a_failed_record_is_absent() {
    const PATH_ENV: &str = "CHARLIEBOT_FSUTIL_WRITER_PATH";
    const INDEX_ENV: &str = "CHARLIEBOT_FSUTIL_WRITER_INDEX";
    const LIMIT_ENV: &str = "CHARLIEBOT_FSUTIL_WRITER_LIMIT";
    const WRITERS: usize = 4;
    const RECORDS: usize = 30;
    const TEST_NAME: &str = "concurrent_appends_leave_whole_lines_and_a_failed_record_is_absent";
    if let Some(path) = std::env::var_os(PATH_ENV) {
      let index: usize = std::env::var(INDEX_ENV)
        .expect("the writer index is set")
        .parse()
        .expect("the index is a number");
      let limit: u64 =
        std::env::var(LIMIT_ENV).expect("the limit is set").parse().expect("the limit is a number");
      if limit > 0 {
        ignore_sigxfsz();
        set_file_size_limit(Some(limit));
      }
      for seq in 0..RECORDS {
        let id = format!("w{index}-{seq}");
        let record = format!("{{\"id\":\"{id}\",\"content\":\"{}\"}}\n", "x".repeat(180));
        match append_line(Path::new(&path), record.as_bytes(), 0o666) {
          Ok(_) => println!("FSUTIL-ACK {id}"),
          Err(_) => println!("FSUTIL-FAIL {id}"),
        }
      }
      return;
    }
    let directory = tempfile::tempdir().expect("the test directory is created");
    let path = directory.path().join("chat_events.jsonl");
    let children: Vec<Child> = (0..WRITERS)
      .map(|index| {
        // Writer 0 runs under a file-size limit that its own records exceed, so some of its appends fail.
        let limit = if index == 0 { 4096 } else { 0 };
        child_command(TEST_NAME)
          .env(PATH_ENV, &path)
          .env(INDEX_ENV, index.to_string())
          .env(LIMIT_ENV, limit.to_string())
          .stdout(Stdio::piped())
          .spawn()
          .expect("the writer runs")
      })
      .collect();
    let mut acked = BTreeSet::new();
    let mut failed = BTreeSet::new();
    for child in children {
      let output = child.wait_with_output().expect("the writer finishes");
      assert!(output.status.success(), "a writer failed: {}", output.status);
      for line in String::from_utf8_lossy(&output.stdout).lines() {
        if let Some(id) = line.strip_prefix("FSUTIL-ACK ") {
          acked.insert(id.to_string());
        } else if let Some(id) = line.strip_prefix("FSUTIL-FAIL ") {
          failed.insert(id.to_string());
        }
      }
    }
    assert!(!failed.is_empty(), "the injected limit makes writer 0 fail some appends");
    assert_eq!(acked.len() + failed.len(), WRITERS * RECORDS, "every append reports one outcome");

    let text = std::fs::read_to_string(&path).expect("the log reads back");
    let mut written = BTreeSet::new();
    for line in text.lines() {
      let event: Value = serde_json::from_str(line).expect("every line is one whole JSON record");
      let id = event["id"].as_str().expect("every record has an id").to_string();
      assert!(written.insert(id.clone()), "a record was written twice: {id}");
    }
    assert_eq!(written, acked, "the log holds exactly the acknowledged records");
    assert!(written.is_disjoint(&failed), "a failed record is absent from the log");
  }
}
