//! The replacement of a stored file that does not wait for the disk (`fsutil::atomic_write_text`).
//!
//! On ext4 a rename onto an existing file starts the new data's flush and can take close to a second on a busy disk.
//! An exchange (`RENAME_EXCHANGE`) starts none: the target changes in one step and the sibling holds the old content.
//! One background thread per process syncs the new content of each file by itself (`fdatasync`, so that no other data of
//! the disk is written out for it) and then deletes that file's old content. A process that stops first leaves the
//! sibling, which keeps the old content readable after a power loss ([`read_json_replaced`]). The next replacement of
//! that file removes it. A process ends only when each of its threads has left the kernel, so an exit can wait for the
//! one sync that runs at that moment; [`stop_background_syncs`] starts no further one.
//!
//! A new file is queued for the same sync, without old content. A file that is created and replaced before its first
//! sync can lose both contents, only in a power loss within the seconds until that sync. This is accepted: a plain
//! rename becomes durable only with the next journal commit (up to 30 s later at `commit=30`), and a new file has no
//! flush at all.
//!
//! The queue holds at most [`MAX_DESCRIPTORS`] files open, however slow the disk is. An entry beyond that is synced by
//! its path. When the file is gone from there, moved away or deleted, the entry is dropped and its siblings stay. Its
//! new content is then left to the kernel's writeback, which is accepted as for a plain rename.

#[cfg(feature = "test-support")]
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::{self, File, Metadata};
use std::io::{self, ErrorKind};
use std::mem;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, Once};
use std::thread::{self, Builder};
use std::time::{Duration, SystemTime};

use nix::errno::Errno;
use nix::fcntl::{AT_FDCWD, RenameFlags, renameat2};
#[cfg(feature = "test-support")]
use nix::sys::signal::Signal;

use crate::control_hold::{self, Position, check_disk_wait_at};

/// How long the sync thread lets replacements collect before it syncs, so that the writes of one step of a turn share
/// one sync for each file.
const MERGE_WAIT: Duration = Duration::from_secs(1);

/// A sibling that no replacement of this process made is deleted only above this age: a younger one can be another
/// process's write that has not been swapped in yet.
const LEFTOVER_AGE: Duration = Duration::from_secs(60);

/// The files the queue keeps open, the batch being synced included: enough for the writes of a few seconds in normal
/// running, and a sixteenth of the usual soft limit of 1024, which leaves the rest to the process.
const MAX_DESCRIPTORS: usize = 64;

/// The [`Descriptor`]s that live.
static DESCRIPTORS: AtomicUsize = AtomicUsize::new(0);

/// One of the [`MAX_DESCRIPTORS`] files the queue may keep open.
struct Descriptor(File);

impl Descriptor {
  /// Keep `file` open if the bound has room, else close it. It never waits.
  fn claim(file: File) -> Option<Self> {
    DESCRIPTORS
      .try_update(Ordering::SeqCst, Ordering::SeqCst, |held| {
        (held < MAX_DESCRIPTORS).then_some(held + 1)
      })
      .ok()
      .map(|_| Self(file))
  }
}

impl Drop for Descriptor {
  fn drop(&mut self) {
    DESCRIPTORS.fetch_sub(1, Ordering::SeqCst);
  }
}

/// Whether the kernel or the file system refused the exchange itself.
fn unsupported(errno: Errno) -> bool {
  matches!(errno, Errno::EINVAL | Errno::ENOSYS | Errno::EOPNOTSUPP)
}

/// What a writer asks to be told once the sync of its file has returned: the path, the open file that was synced
/// (readable, at its start) and its metadata from before the sync. It runs on the sync thread.
pub type SyncObserver = Arc<dyn Fn(&Path, &File, &Metadata) + Send + Sync>;

/// The writes of one file that wait for their sync.
struct Unsynced {
  /// The last queued content, synced when the file has left its path: the descriptor follows a move. None when the
  /// bound had no room.
  newest: Option<Descriptor>,
  /// The siblings that hold replaced content.
  old: Vec<PathBuf>,
  /// The newest observer a writer of the file gave.
  observer: Option<SyncObserver>,
}

#[derive(Default)]
struct Queue {
  files: HashMap<PathBuf, Unsynced>,
  syncing: bool,
}

static QUEUE: LazyLock<Mutex<Queue>> = LazyLock::new(Mutex::default);
static QUEUED: Condvar = Condvar::new();
static STOPPED: AtomicBool = AtomicBool::new(false);
/// Set by a test, to have a stop arrive while the sync thread looks a file up.
#[cfg(test)]
static STOP_AFTER_METADATA: AtomicBool = AtomicBool::new(false);

/// Start no further background sync in this process, whose stop has begun. What still waits for one keeps its sibling.
pub fn stop_background_syncs() {
  STOPPED.store(true, Ordering::SeqCst);
}

fn queue() -> MutexGuard<'static, Queue> {
  QUEUE.lock().expect("the replacement queue mutex is not poisoned")
}

/// Publish `sibling`, whose open descriptor is `newest`, as `path`. A target that exists is exchanged with, also one
/// that another writer creates during the call. A file system without the exchange takes the plain rename.
pub(crate) fn swap_in(
  sibling: &Path,
  path: &Path,
  newest: File,
  waits_at: Position,
  observer: Option<SyncObserver>,
) -> io::Result<()> {
  loop {
    match fs::symlink_metadata(path) {
      Ok(target) if !target.is_dir() => match exchange(sibling, path) {
        Ok(()) => {
          write_step("exchange");
          #[cfg(feature = "test-support")]
          EXCHANGES.fetch_add(1, Ordering::SeqCst);
          enqueue(path, Some(sibling.to_path_buf()), newest, observer);
          return Ok(());
        }
        Err(errno) if unsupported(errno) => {
          check_disk_wait_at(waits_at);
          fs::rename(sibling, path)?;
          write_step("rename-over");
          // A plain rename syncs nothing before it returns, so an observer still needs the background sync.
          if observer.is_some() {
            enqueue(path, None, newest, observer);
          }
          return Ok(());
        }
        // The target is gone since the check: the write is of a new file.
        Err(Errno::ENOENT) => {}
        Err(errno) => return Err(errno.into()),
      },
      // A plain rename could overwrite a file that took the directory's place.
      Ok(_) => return Err(Errno::EISDIR.into()),
      Err(error) if error.kind() == ErrorKind::NotFound => {}
      Err(error) => return Err(error),
    }
    #[cfg(test)]
    if let Some(hook) = BEFORE_NEW_RENAME.take() {
      hook();
    }
    match renameat2(AT_FDCWD, sibling, AT_FDCWD, path, RenameFlags::RENAME_NOREPLACE) {
      Ok(()) => break,
      // Another writer created the target since the lookup: look again, and exchange with it.
      Err(Errno::EEXIST) => {}
      Err(errno) if unsupported(errno) => {
        control_hold::rename(sibling, path, waits_at)?;
        break;
      }
      Err(errno) => return Err(errno.into()),
    }
  }
  enqueue(path, None, newest, observer);
  Ok(())
}

#[cfg(test)]
thread_local! {
  /// Set by a test, to run code between the lookup that finds no target and the rename.
  static BEFORE_NEW_RENAME: Cell<Option<Box<dyn FnOnce()>>> = const { Cell::new(None) };
}

fn exchange(sibling: &Path, path: &Path) -> Result<(), Errno> {
  #[cfg(feature = "test-support")]
  if REFUSE_EXCHANGE.get() {
    return Err(Errno::EINVAL);
  }
  renameat2(AT_FDCWD, sibling, AT_FDCWD, path, RenameFlags::RENAME_EXCHANGE)
}

fn enqueue(path: &Path, old: Option<PathBuf>, newest: File, observer: Option<SyncObserver>) {
  static THREAD: Once = Once::new();
  THREAD.call_once(|| {
    Builder::new()
      .name("replaced-file-sync".to_string())
      .spawn(sync_replaced_files)
      .expect("the replaced-file sync thread starts");
  });
  let mut queue = queue();
  let (mut replaced, earlier) = queue
    .files
    .remove(path)
    .map_or_else(|| (Vec::new(), None), |unsynced| (unsynced.old, unsynced.observer));
  replaced.extend(old);
  // The removed entry has given its descriptor back, so a file that is replaced again keeps one.
  let newest = Descriptor::claim(newest);
  let observer = observer.or(earlier);
  queue.files.insert(path.to_path_buf(), Unsynced { newest, old: replaced, observer });
  QUEUED.notify_one();
}

fn sync_replaced_files() {
  loop {
    drop(
      QUEUED
        .wait_while(queue(), |queue| queue.files.is_empty())
        .expect("the replacement queue mutex is not poisoned"),
    );
    thread::sleep(merge_wait());
    let batch = {
      let mut queue = queue();
      queue.syncing = true;
      mem::take(&mut queue.files)
    };
    sync_then_delete(batch);
    queue().syncing = false;
  }
}

fn merge_wait() -> Duration {
  #[cfg(feature = "test-support")]
  if SKIP_MERGE_WAIT.load(Ordering::SeqCst) {
    return Duration::ZERO;
  }
  MERGE_WAIT
}

/// For each path of `batch`, sync its newest content and only then delete the content that it replaced. A failed sync
/// keeps the siblings of its own file.
fn sync_then_delete(batch: HashMap<PathBuf, Unsynced>) {
  #[cfg(feature = "test-support")]
  let _gate = hold_background_syncs();
  for (path, Unsynced { newest, old, observer }) in batch {
    if STOPPED.load(Ordering::SeqCst) {
      return;
    }
    // The content at the path now replaced every queued sibling, whichever order two writers of the file queued in.
    let current = File::open(&path);
    let file = match (&current, &newest) {
      (Ok(current), _) => current,
      (Err(_), Some(newest)) => &newest.0,
      // Nothing of the file is known to be synced, so its siblings stay.
      (Err(error), None) => {
        if error.kind() != ErrorKind::NotFound {
          tracing::error!(path = %path.display(), error = %error, "replaced_file_sync_failed");
        } else if !old.is_empty() {
          tracing::warn!(path = %path.display(), "replaced_file_gone_keeps_siblings");
        }
        continue;
      }
    };
    let metadata = file.metadata();
    #[cfg(test)]
    if STOP_AFTER_METADATA.load(Ordering::SeqCst) {
      stop_background_syncs();
    }
    // Opening the file or reading its metadata can block across a stop request.
    if STOPPED.load(Ordering::SeqCst) {
      return;
    }
    let synced = metadata.and_then(|metadata| file.sync_data().map(|()| metadata));
    let metadata = match synced {
      Ok(metadata) => metadata,
      Err(error) => {
        tracing::error!(path = %path.display(), error = %error, "replaced_file_sync_failed");
        continue;
      }
    };
    #[cfg(feature = "test-support")]
    SYNCS.fetch_add(1, Ordering::SeqCst);
    write_step("synced");
    // A file that has left its path takes its document with it, so only the file at the path is reported.
    if let (Some(observer), Ok(current)) = (&observer, &current) {
      observer(&path, current, &metadata);
    }
    #[cfg(feature = "test-support")]
    if !old.is_empty() {
      REPLACED_SYNCS.fetch_add(1, Ordering::SeqCst);
    }
    // A new file replaced nothing, so its directory is not listed.
    if old.is_empty() {
      continue;
    }
    for old in &old {
      remove_sibling(old);
      write_step("deleted");
    }
    // Leftovers of a stopped process: older than the synced content, so it has replaced them.
    let Ok(synced) = metadata.modified() else { continue };
    for (modified, sibling) in siblings(&path) {
      if modified < synced && modified.elapsed().is_ok_and(|age| age > LEFTOVER_AGE) {
        remove_sibling(&sibling);
      }
    }
  }
}

/// The siblings of `path` with their modification times. A directory that cannot be listed has none.
fn siblings(path: &Path) -> Vec<(SystemTime, PathBuf)> {
  let (Some(parent), Some(name)) = (path.parent(), path.file_name().and_then(|name| name.to_str()))
  else {
    return Vec::new();
  };
  let Ok(entries) = fs::read_dir(parent) else { return Vec::new() };
  entries
    .flatten()
    .filter(|entry| entry.file_name().to_str().and_then(sibling_target_name) == Some(name))
    .filter_map(|entry| Some((entry.metadata().ok()?.modified().ok()?, entry.path())))
    .collect()
}

/// Whether `name` has the shape of the sibling that the writes of `fsutil` use: `.<name>.<uuid hex>.tmp`. A
/// listing of a directory that a write is filling skips these, because a crash mid-write can leave one behind.
pub fn is_sibling_name(name: &OsStr) -> bool {
  name.to_str().and_then(sibling_target_name).is_some()
}

/// The `<name>` that the sibling `.<name>.<uuid hex>.tmp` was written for, or `None` when `sibling` has another shape.
pub fn sibling_target_name(sibling: &str) -> Option<&str> {
  let (name, uuid) = sibling.strip_prefix('.')?.strip_suffix(".tmp")?.rsplit_once('.')?;
  (uuid.len() == 32 && uuid.bytes().all(|byte| byte.is_ascii_hexdigit())).then_some(name)
}

/// Remove the sibling that a failed write left behind. A sibling that was never created is not an error.
pub(crate) fn remove_sibling(temporary: &Path) {
  if let Err(error) = std::fs::remove_file(temporary)
    && error.kind() != ErrorKind::NotFound
  {
    tracing::warn!(path = %temporary.display(), error = %error, "atomic_write_cleanup_failed");
  }
}

#[cfg(feature = "test-support")]
thread_local! {
  /// This thread's write steps, in order: `sync` and `rename` for a synced write; `written`, then `exchange` or
  /// `rename-over` for a replacement by `fsutil::atomic_write_text`.
  static WRITE_STEPS: RefCell<Vec<&'static str>> = const { RefCell::new(Vec::new()) };
}

/// Clear this thread's recorded write steps.
#[cfg(feature = "test-support")]
pub fn clear_synced_write_steps() {
  WRITE_STEPS.with(|steps| steps.borrow_mut().clear());
}

/// This thread's recorded write steps, in order.
#[cfg(feature = "test-support")]
pub fn synced_write_steps() -> Vec<&'static str> {
  WRITE_STEPS.with(|steps| steps.borrow().clone())
}

/// Record `step`. A test child that names it in `CHARLIEBOT_FSUTIL_KILL_AT` is killed here.
#[cfg(feature = "test-support")]
pub(crate) fn write_step(step: &'static str) {
  WRITE_STEPS.with(|steps| steps.borrow_mut().push(step));
  if std::env::var("CHARLIEBOT_FSUTIL_KILL_AT").is_ok_and(|at| at == step) {
    let _ = nix::sys::signal::raise(Signal::SIGKILL);
  }
}

#[cfg(not(feature = "test-support"))]
pub(crate) fn write_step(_step: &'static str) {}

/// Read and decode a JSON file that `atomic_write_text` replaces. A target that `decode` rejects, which a power loss
/// before the background sync leaves, answers with the newest sibling that `decode` accepts, and with the target's own
/// error when none is accepted. The call writes nothing: the next replacement takes the damaged target away. A target
/// that decodes costs no further disk call.
pub fn read_json_replaced<T, E: From<io::Error>>(
  path: &Path,
  decode: impl Fn(&str) -> Result<T, E>,
) -> Result<T, E> {
  // A blank text is offered to `decode` only as the answer of last resort: a reader may take it for "no record".
  let accepted = |bytes: &[u8]| {
    let text = std::str::from_utf8(bytes).ok().filter(|text| !text.trim().is_empty())?;
    decode(text).ok()
  };
  let accepted_at = |path: &Path| accepted(&fs::read(path).ok()?);
  let bytes = fs::read(path)?;
  if let Some(value) = accepted(&bytes) {
    return Ok(value);
  }
  let mut candidates = siblings(path);
  candidates.sort();
  let good = candidates
    .into_iter()
    .rev()
    .find_map(|(_, sibling)| accepted_at(&sibling).map(|value| (sibling, value)));
  // A writer can publish while the siblings are read, and its sync then deletes them.
  if let Some(current) = accepted_at(path) {
    return Ok(current);
  }
  if let Some((sibling, value)) = good {
    tracing::warn!(path = %path.display(), from = %sibling.display(), "replaced_file_read_from_sibling");
    return Ok(value);
  }
  decode(&io::read_to_string(bytes.as_slice())?)
}

#[cfg(feature = "test-support")]
thread_local! {
  static REFUSE_EXCHANGE: Cell<bool> = const { Cell::new(false) };
}
#[cfg(feature = "test-support")]
static SYNC_GATE: Mutex<()> = Mutex::new(());
#[cfg(feature = "test-support")]
static SKIP_MERGE_WAIT: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "test-support")]
static SYNCS: AtomicUsize = AtomicUsize::new(0);
#[cfg(feature = "test-support")]
static REPLACED_SYNCS: AtomicUsize = AtomicUsize::new(0);
#[cfg(feature = "test-support")]
static EXCHANGES: AtomicUsize = AtomicUsize::new(0);

/// The replacements by exchange this process has made.
#[cfg(feature = "test-support")]
pub fn exchanged_replacements() -> usize {
  EXCHANGES.load(Ordering::SeqCst)
}

/// Make this thread's exchanges answer `EINVAL`, as a file system without the exchange does.
#[cfg(feature = "test-support")]
pub fn refuse_exchange(refuse: bool) {
  REFUSE_EXCHANGE.set(refuse);
}

/// While the returned value lives, no background sync of this process runs or finishes.
#[cfg(feature = "test-support")]
pub struct HeldSyncs(#[allow(dead_code)] MutexGuard<'static, ()>);

/// Hold the background syncs of this process, after the one that is running ends.
#[cfg(feature = "test-support")]
pub fn hold_background_syncs() -> HeldSyncs {
  HeldSyncs(SYNC_GATE.lock().expect("the sync gate mutex is not poisoned"))
}

/// Start each background sync of this process as soon as a replacement is queued, for a test that waits for it.
#[cfg(feature = "test-support")]
pub fn skip_merge_wait() {
  SKIP_MERGE_WAIT.store(true, Ordering::SeqCst);
}

/// The background syncs this process has completed.
#[cfg(feature = "test-support")]
pub fn background_syncs() -> usize {
  SYNCS.load(Ordering::SeqCst)
}

/// The background syncs of files that replaced a content, one for each such file of a batch.
#[cfg(feature = "test-support")]
pub fn replaced_file_syncs() -> usize {
  REPLACED_SYNCS.load(Ordering::SeqCst)
}

/// Block until no replacement waits for its sync.
#[cfg(feature = "test-support")]
pub fn wait_for_background_syncs() {
  loop {
    let queue = queue();
    if queue.files.is_empty() && !queue.syncing {
      return;
    }
    drop(queue);
    thread::sleep(Duration::from_millis(1));
  }
}

#[cfg(test)]
mod tests {
  use std::cell::Cell;
  use std::panic::Location;
  use std::process::Command;

  use serde_json::Value;
  use tempfile::TempDir;

  use super::*;
  use crate::control_hold::ControlHold;
  use crate::fsutil::atomic_write_text;

  fn document(version: u32) -> String {
    format!("{{\"version\": {version}}}")
  }

  /// A record of this module's tests: a JSON object with a `version`.
  fn decode(text: &str) -> io::Result<String> {
    serde_json::from_str::<Value>(text)?.get("version").ok_or(ErrorKind::InvalidData)?;
    Ok(text.to_string())
  }

  fn read(path: &Path) -> String {
    read_json_replaced(path, decode).expect("the file reads")
  }

  fn sibling_texts(directory: &Path) -> Vec<String> {
    let mut texts: Vec<String> = fs::read_dir(directory)
      .expect("the directory lists")
      .map(|entry| entry.expect("the entry reads"))
      .filter(|entry| is_sibling_name(&entry.file_name()))
      .map(|entry| fs::read_to_string(entry.path()).expect("the sibling reads"))
      .collect();
    texts.sort();
    texts
  }

  /// A damaged `state.json` beside an older good sibling, a newer good one, and a newest one that is valid JSON but no
  /// record.
  fn damaged_beside_siblings(damaged: &str) -> (TempDir, PathBuf) {
    let directory = tempfile::tempdir().expect("the test directory is created");
    let path = directory.path().join("state.json");
    fs::write(&path, damaged).expect("the damaged target is written");
    for (digit, text) in [(1, document(1)), (2, document(2)), (3, "{}".to_string())] {
      let name = format!(".state.json.{digit:032}.tmp");
      fs::write(directory.path().join(name), text).expect("a sibling is written");
    }
    (directory, path)
  }

  /// Two stores' readers can create one record. The holder of the control lock that loses that race exchanges with the
  /// other writer's file, so it starts no flush, and that content stays readable until the new one is synced.
  #[test]
  fn a_holder_exchanges_with_a_target_that_appears_after_its_lookup() {
    skip_merge_wait();
    let directory = tempfile::tempdir().expect("the test directory is created");
    let path = directory.path().join("state.json");
    let held_syncs = hold_background_syncs();
    let other = path.clone();
    BEFORE_NEW_RENAME.set(Some(Box::new(move || {
      fs::write(other, document(1)).expect("the other writer creates the target");
    })));
    {
      let _hold = ControlHold::enter(Location::caller());
      atomic_write_text(&path, &document(2)).expect("the holder's write lands");
    }
    assert_eq!(fs::read_to_string(&path).unwrap(), document(2));
    assert_eq!(sibling_texts(directory.path()), [document(1)]);
    drop(held_syncs);
    wait_for_background_syncs();
    assert_eq!(sibling_texts(directory.path()), Vec::<String>::new());
  }

  #[test]
  fn a_damaged_target_answers_with_its_newest_good_sibling_and_stays_as_it_is() {
    for damaged in ["", "{\"version\": ", "\0\0\0\0"] {
      let (_directory, path) = damaged_beside_siblings(damaged);
      clear_synced_write_steps();
      assert_eq!(read(&path), document(2), "{damaged:?}");
      assert_eq!(fs::read_to_string(&path).unwrap(), damaged);
      assert_eq!(synced_write_steps(), Vec::<&str>::new());
    }
  }

  #[test]
  fn a_writer_at_any_point_of_a_damaged_read_keeps_its_content() {
    // The reader calls `decode` on the target, on two siblings and on the target again: the writer publishes, and its
    // sync deletes the siblings, inside each of these calls.
    skip_merge_wait();
    for point in 1..=4 {
      let (_directory, path) = damaged_beside_siblings("{\"version\": ");
      let calls = Cell::new(0);
      clear_synced_write_steps();
      let text = read_json_replaced(&path, |text| {
        calls.set(calls.get() + 1);
        if calls.get() == point {
          atomic_write_text(&path, &document(9)).expect("the writer publishes");
          wait_for_background_syncs();
        }
        decode(text)
      })
      .expect("the file reads");
      assert!(calls.get() >= point, "point {point} was not reached");
      assert!(text == document(9) || text == document(2), "point {point}: {text}");
      assert_eq!(fs::read_to_string(&path).unwrap(), document(9), "point {point}");
      assert_eq!(synced_write_steps(), ["written", "exchange"], "point {point}");
    }
  }

  /// Run in a child: replace `state.json` as the variables say, and then be gone.
  const CHILD_DIR: &str = "CHARLIEBOT_REPLACE_TEST_DIR";
  const CHILD_REFUSED: &str = "CHARLIEBOT_REPLACE_TEST_REFUSED";
  const CHILD_STOPPED: &str = "CHARLIEBOT_REPLACE_TEST_STOPPED";
  const CHILD_TEST: &str = "replace::tests::the_replacing_child";

  #[test]
  fn the_replacing_child() {
    let Some(directory) = std::env::var_os(CHILD_DIR) else { return };
    let path = Path::new(&directory).join("state.json");
    refuse_exchange(std::env::var_os(CHILD_REFUSED).is_some());
    skip_merge_wait();
    let replacements = std::env::var("CHARLIEBOT_REPLACE_TEST_COUNT").unwrap().parse().unwrap();
    let held = std::env::var_os("CHARLIEBOT_FSUTIL_KILL_AT").is_none().then(hold_background_syncs);
    for version in 1..=replacements {
      atomic_write_text(&path, &document(version)).expect("the replacement lands");
    }
    if std::env::var_os(CHILD_STOPPED).is_some() {
      STOP_AFTER_METADATA.store(true, Ordering::SeqCst);
      drop(held);
      wait_for_background_syncs();
      assert!(STOPPED.load(Ordering::SeqCst));
      assert_eq!(background_syncs(), 0, "a stop starts no sync");
    } else {
      // Never released: the child ends before any sync.
      mem::forget(held);
    }
    if std::env::var_os("CHARLIEBOT_FSUTIL_KILL_AT").is_some() {
      wait_for_background_syncs();
    }
  }

  fn run_child(directory: &Path, refused: bool, count: u32, kill_at: Option<&str>) {
    let mut command = Command::new(std::env::current_exe().expect("the test binary path is known"));
    command
      .args(["--exact", CHILD_TEST])
      .env(CHILD_DIR, directory)
      .env("CHARLIEBOT_REPLACE_TEST_COUNT", count.to_string());
    if refused {
      command.env(CHILD_REFUSED, "1");
    }
    if let Some(step) = kill_at {
      command.env("CHARLIEBOT_FSUTIL_KILL_AT", step);
    }
    let status = command.status().expect("the child runs");
    assert_eq!(status.success(), kill_at.is_none(), "{kill_at:?}: {status}");
  }

  #[test]
  fn a_kill_at_any_step_leaves_the_old_or_the_new_content() {
    // The row without an old content is a new file: it reaches its background sync without a later replacement.
    for (old, refused, step) in [
      (true, false, "written"),
      (true, false, "exchange"),
      (true, false, "synced"),
      (true, false, "deleted"),
      (true, true, "written"),
      (true, true, "rename-over"),
      (false, false, "synced"),
    ] {
      let directory = tempfile::tempdir().expect("the test directory is created");
      let path = directory.path().join("state.json");
      if old {
        fs::write(&path, document(0)).expect("the old content is written");
      }
      run_child(directory.path(), refused, 1, Some(step));
      let text = read(&path);
      assert!(text == document(0) || text == document(1), "{step}: {text}");
    }
  }

  #[test]
  fn a_stop_before_the_first_sync_keeps_every_older_content() {
    let directory = tempfile::tempdir().expect("the test directory is created");
    let path = directory.path().join("state.json");
    fs::write(&path, document(0)).expect("the old content is written");
    run_child(directory.path(), false, 3, None);
    assert_eq!(read(&path), document(3));
    assert_eq!(sibling_texts(directory.path()), [document(0), document(1), document(2)]);
  }

  #[test]
  #[ignore = "integration"]
  fn a_stop_starts_no_further_sync_and_keeps_the_replaced_content() {
    let directory = tempfile::tempdir().expect("the test directory is created");
    let path = directory.path().join("state.json");
    fs::write(&path, document(0)).expect("the old content is written");
    let status = Command::new(std::env::current_exe().expect("the test binary path is known"))
      .args(["--exact", CHILD_TEST])
      .env(CHILD_DIR, directory.path())
      .env("CHARLIEBOT_REPLACE_TEST_COUNT", "1")
      .env(CHILD_STOPPED, "1")
      .status()
      .expect("the child runs");
    assert!(status.success(), "{status}");
    assert_eq!(sibling_texts(directory.path()), [document(0)]);
  }

  #[test]
  fn a_failed_sync_keeps_only_the_replaced_content_of_its_own_file() {
    let directory = tempfile::tempdir().expect("the test directory is created");
    let mut batch = HashMap::new();
    let mut entry = |name: &str| {
      let path = directory.path().join(name);
      let old = directory.path().join(format!(".{name}.{:032}.tmp", 1));
      fs::write(&old, name).expect("the replaced content is written");
      let newest = File::create(&path).expect("the new content is written");
      batch.insert(
        path.clone(),
        Unsynced { newest: Descriptor::claim(newest), old: vec![old], observer: None },
      );
      path
    };
    let failing = entry("failing");
    for name in ["a", "b", "c", "d"] {
      entry(name);
    }
    // `fdatasync` of a character device answers EINVAL.
    fs::remove_file(&failing).expect("the new content is removed");
    std::os::unix::fs::symlink("/dev/null", &failing).expect("the failing target is linked");
    sync_then_delete(batch);
    assert_eq!(sibling_texts(directory.path()), ["failing"]);
  }

  #[test]
  fn an_entry_without_a_descriptor_keeps_its_siblings_once_its_file_is_gone() {
    let directory = tempfile::tempdir().expect("the test directory is created");
    let mut batch = HashMap::new();
    for name in ["replaced-again", "moved-away", "deleted"] {
      let path = directory.path().join(name);
      let old = directory.path().join(format!(".{name}.{:032}.tmp", 1));
      fs::write(&old, name).expect("the replaced content is written");
      fs::write(&path, "new").expect("the new content is written");
      batch.insert(path, Unsynced { newest: None, old: vec![old], observer: None });
    }
    let file = |name: &str| directory.path().join(name);
    fs::write(file("newer"), "newer").expect("the newer content is written");
    fs::rename(file("newer"), file("replaced-again")).expect("the file is replaced again");
    fs::rename(file("moved-away"), file("elsewhere")).expect("the file is moved away");
    fs::remove_file(file("deleted")).expect("the file is deleted");
    sync_then_delete(batch);
    assert_eq!(sibling_texts(directory.path()), ["deleted", "moved-away"]);
  }

  const BOUND_CHILD_DIR: &str = "CHARLIEBOT_REPLACE_TEST_BOUND_DIR";

  /// Run in a child with a low limit of open files: write many files while no sync can run.
  #[test]
  fn the_writing_child_with_few_descriptors() {
    let Some(directory) = std::env::var_os(BOUND_CHILD_DIR) else { return };
    let directory = PathBuf::from(directory);
    let files: Vec<PathBuf> = (0..2500).map(|index| directory.join(index.to_string())).collect();
    for path in &files[..500] {
      fs::write(path, document(0)).expect("the old content is written");
    }
    skip_merge_wait();
    let held = hold_background_syncs();
    let open = || fs::read_dir("/proc/self/fd").expect("the descriptors list").count();
    let before = open();
    for path in &files {
      atomic_write_text(path, &document(1)).expect("the write lands");
    }
    assert!(open() <= before + MAX_DESCRIPTORS, "{} open, {before} before", open());
    drop(held);
    wait_for_background_syncs();
    assert_eq!(background_syncs(), files.len());
    for path in &files {
      assert_eq!(fs::read_to_string(path).expect("the file reads"), document(1));
    }
    assert_eq!(sibling_texts(&directory), Vec::<String>::new());
  }

  #[test]
  #[ignore = "integration"]
  fn many_writes_under_a_held_sync_stay_within_a_low_limit_of_open_files() {
    let directory = tempfile::tempdir().expect("the test directory is created");
    let status = Command::new("sh")
      .args(["-c", "ulimit -Sn 128 && exec \"$0\" \"$@\""])
      .arg(std::env::current_exe().expect("the test binary path is known"))
      .args(["--exact", "replace::tests::the_writing_child_with_few_descriptors"])
      .env(BOUND_CHILD_DIR, directory.path())
      .status()
      .expect("the child runs");
    assert!(status.success(), "{status}");
  }

  #[test]
  fn a_sync_deletes_the_replaced_content_and_an_old_leftover() {
    skip_merge_wait();
    let directory = tempfile::tempdir().expect("the test directory is created");
    let path = directory.path().join("state.json");
    fs::write(&path, document(0)).expect("the old content is written");
    let leftover = directory.path().join(format!(".state.json.{:032}.tmp", 1));
    File::create(&leftover)
      .and_then(|file| file.set_modified(SystemTime::now() - 2 * LEFTOVER_AGE))
      .expect("an old leftover is written");
    atomic_write_text(&path, &document(1)).expect("the replacement lands");
    wait_for_background_syncs();
    assert_eq!(sibling_texts(directory.path()), Vec::<String>::new());
  }
}
