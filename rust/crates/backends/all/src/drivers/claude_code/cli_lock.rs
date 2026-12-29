//! The Claude CLI's refresh lock as a renewal takes it: the directory `.oauth_refresh.lock` and the owner record
//! `.oauth_refresh.lock.owner` beside it, both in the login's config directory.
//!
//! The owner record has the CLI's own form, so the CLI reads a lock this process took the way it reads its own. A lock
//! whose owner is alive is never touched. A lock whose owner is provably dead, or a lock with no owner that is as old as
//! the CLI's stale threshold, is reclaimed. A reclaim moves the directory and the owner record to private names before it
//! removes them, then checks what it moved, so a lock that a live process took in between is put back.

use std::ffi::CString;
use std::fs::{self, Metadata};
use std::io::{self, ErrorKind};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use charliebot_core::fsutil;
use charliebot_core::proc_identity::{self, StatFields};
use serde::Deserialize;
use serde_json::json;

pub(super) const CLI_LOCK_DIR: &str = ".oauth_refresh.lock";
pub(super) const CLI_LOCK_OWNER: &str = ".oauth_refresh.lock.owner";
pub(super) const LOCK_HELD: &str =
  "the Claude CLI's refresh lock is held by another process; the credentials were not changed";

/// The age at which a lock directory with no owner record is stale. Measured with CLI 2.1.345: such a lock was taken
/// over 60 to 62 seconds after its creation, at the CLI's polling interval.
const CLI_STALE_AFTER: Duration = Duration::from_secs(60);

/// Serializes this process's reclaims, so two of them never move the same lock.
static RECLAIM: Mutex<()> = Mutex::new(());

/// The outcome of taking the lock.
pub(super) enum Take {
  Taken(CliLock),
  /// The lock stays where it is. The text is the cause the renewal reports.
  Refused(String),
}

/// The CLI's refresh lock, held by this process. Dropping it removes the owner record, then the lock directory.
pub(super) struct CliLock {
  dir: PathBuf,
  owner: PathBuf,
}

/// The owner record's fields that decide liveness. The names are the CLI's.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OwnerRecord {
  pid: u32,
  proc_start: String,
  pid_domain: String,
}

/// What a lock directory is, so a reclaim can tell the directory it judged from one a live process made since. Nothing is
/// written inside the lock directory, so its modification time stays at its creation.
#[derive(PartialEq)]
struct Identity {
  ino: u64,
  modified: SystemTime,
}

impl Identity {
  fn of(meta: &Metadata) -> anyhow::Result<Self> {
    Ok(Self {
      ino: meta.ino(),
      modified: meta.modified().context("reading the lock directory's time")?,
    })
  }
}

impl CliLock {
  /// Takes the lock beside `credentials`, after reclaiming it when its owner is provably dead.
  pub(super) fn take(credentials: &Path) -> anyhow::Result<Take> {
    let dir = credentials.with_file_name(CLI_LOCK_DIR);
    let owner = credentials.with_file_name(CLI_LOCK_OWNER);
    if let Some(cause) = reclaim_if_stale(&dir, &owner)? {
      return Ok(Take::Refused(cause));
    }
    match fs::create_dir(&dir) {
      Ok(()) => {}
      Err(error) if error.kind() == ErrorKind::AlreadyExists => {
        return Ok(Take::Refused(LOCK_HELD.to_string()));
      }
      Err(error) => return Err(error).with_context(|| format!("locking {}", dir.display())),
    }
    // Built before the owner write, so a failed write still drops the lock directory this process created.
    let lock = Self { dir, owner };
    let pid = std::process::id();
    let record = owner_record(pid, &process_start_of(pid)?)?;
    fsutil::atomic_write_mode(&lock.owner, record.as_bytes(), 0o600)
      .with_context(|| format!("writing {}", lock.owner.display()))?;
    Ok(Take::Taken(lock))
  }
}

impl Drop for CliLock {
  fn drop(&mut self) {
    let released = match fs::remove_file(&self.owner) {
      Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
      result => result,
    }
    .and_then(|()| fs::remove_dir(&self.dir));
    if let Err(error) = released {
      tracing::error!(
        target: charliebot_core::logging::AGENTS_LOG_TARGET,
        path = %self.dir.display(),
        error = %error,
        "claude_cli_refresh_lock_release_failed"
      );
    }
  }
}

/// `None` when the lock is free, because it was absent or was reclaimed. `Some` names why a held lock stays.
fn reclaim_if_stale(dir: &Path, owner: &Path) -> anyhow::Result<Option<String>> {
  let _serial = RECLAIM.lock().unwrap_or_else(PoisonError::into_inner);
  let meta = match fs::metadata(dir) {
    Ok(meta) => meta,
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
    Err(error) => return Err(error).with_context(|| format!("reading {}", dir.display())),
  };
  let expected = read_owner(owner)?;
  if let Some(cause) = keeps_lock(&meta, expected.as_deref())? {
    return Ok(Some(cause));
  }
  let identity = Identity::of(&meta)?;
  let freed = move_aside(dir, owner, &identity, expected.as_deref())?;
  Ok((!freed).then(|| LOCK_HELD.to_string()))
}

/// The cause that keeps a held lock in place. `None` when the lock is stale: its owner is provably dead, or it has no
/// owner and is as old as the CLI's stale threshold.
fn keeps_lock(meta: &Metadata, owner: Option<&str>) -> anyhow::Result<Option<String>> {
  let Some(text) = owner else {
    let age = SystemTime::now().duration_since(meta.modified()?).unwrap_or_default();
    return Ok((age < CLI_STALE_AFTER).then(|| LOCK_HELD.to_string()));
  };
  let record: OwnerRecord = match serde_json::from_str(text) {
    Ok(record) => record,
    Err(error) => return Ok(Some(format!("the CLI lock's owner record is unreadable: {error}"))),
  };
  if record.pid_domain != pid_domain()? {
    return Ok(Some(format!(
      "the CLI lock's owner runs in another process namespace ({})",
      record.pid_domain
    )));
  }
  Ok(is_alive(record.pid, &record.proc_start)?.then(|| LOCK_HELD.to_string()))
}

/// Moves the lock directory and its owner record to private names, checks that they are the ones judged, and removes
/// them. `false` when a live process had taken the lock in between; whatever was moved is put back.
fn move_aside(
  dir: &Path,
  owner: &Path,
  identity: &Identity,
  expected: Option<&str>,
) -> anyhow::Result<bool> {
  let moved_dir = tombstone(dir);
  match move_no_replace(dir, &moved_dir) {
    Ok(()) => {}
    // The lock was released after it was judged, so the next take creates a new one.
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(true),
    Err(error) => return Err(error).with_context(|| format!("moving {}", dir.display())),
  }
  let moved =
    fs::metadata(&moved_dir).with_context(|| format!("reading {}", moved_dir.display()))?;
  if Identity::of(&moved)? != *identity {
    restore(&moved_dir, dir)?;
    return Ok(false);
  }
  let moved_owner = tombstone(owner);
  let owner_matches = match move_no_replace(owner, &moved_owner) {
    Ok(()) => {
      let actual = read_owner(&moved_owner)?;
      if actual.as_deref() == expected {
        fs::remove_file(&moved_owner)
          .with_context(|| format!("removing {}", moved_owner.display()))?;
        true
      } else {
        restore(&moved_owner, owner)?;
        false
      }
    }
    // The owner record is gone already, so nothing else names the directory.
    Err(error) if error.kind() == ErrorKind::NotFound => true,
    Err(error) => return Err(error).with_context(|| format!("moving {}", owner.display())),
  };
  // The directory judged dead is empty, as the CLI and this process leave it, so its removal is the last step.
  fs::remove_dir(&moved_dir).with_context(|| format!("removing {}", moved_dir.display()))?;
  Ok(owner_matches)
}

/// Puts a moved entry back at `original`. The move fails rather than replace an entry a live process made there.
fn restore(moved: &Path, original: &Path) -> anyhow::Result<()> {
  move_no_replace(moved, original)
    .with_context(|| format!("restoring {} from {}", original.display(), moved.display()))
}

/// A private name beside `path` for an entry a reclaim moves aside. It is unique to this process and moment.
fn tombstone(path: &Path) -> PathBuf {
  let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
  let name = path.file_name().expect("a lock path has a file name").to_string_lossy();
  path.with_file_name(format!("{name}.reclaim.{}.{nanos}", std::process::id()))
}

/// Renames `from` to `to` unless `to` exists. The kernel makes the check and the rename one step.
fn move_no_replace(from: &Path, to: &Path) -> io::Result<()> {
  let from = path_cstring(from)?;
  let to = path_cstring(to)?;
  // SAFETY: both paths are NUL-terminated strings that outlive the call, and AT_FDCWD makes them relative to the
  // working directory, as the path arguments already are.
  let status = unsafe {
    libc::renameat2(
      libc::AT_FDCWD,
      from.as_ptr(),
      libc::AT_FDCWD,
      to.as_ptr(),
      libc::RENAME_NOREPLACE,
    )
  };
  if status == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

fn path_cstring(path: &Path) -> io::Result<CString> {
  CString::new(path.as_os_str().as_bytes())
    .map_err(|error| io::Error::new(ErrorKind::InvalidInput, error))
}

fn read_owner(owner: &Path) -> anyhow::Result<Option<String>> {
  match fs::read_to_string(owner) {
    Ok(text) => Ok(Some(text)),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
    Err(error) => Err(error).with_context(|| format!("reading {}", owner.display())),
  }
}

/// The owner record the CLI writes for the process `pid` whose start time is `proc_start`. Its domain fields name this
/// host's pid namespace. `parentPid` is the parent of the process that writes the record.
pub(super) fn owner_record(pid: u32, proc_start: &str) -> anyhow::Result<String> {
  let host = charliebot_core::hostname::os_name()
    .context("reading the hostname")?
    .into_string()
    .map_err(|name| anyhow::anyhow!("the hostname is not UTF-8: {name:?}"))?;
  let namespace = pid_namespace()?;
  let born_ms = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs_f64() * 1000.0;
  Ok(
    json!({
      "pid": pid,
      "procStart": proc_start,
      "pidDomain": pid_domain()?,
      "pidSpace": format!("{host}#{namespace}"),
      "lockBirthtimeMs": born_ms,
      "legacyLockBirthtimeMs": born_ms,
      "parentPid": std::os::unix::process::parent_id(),
    })
    .to_string(),
  )
}

/// `linux:<machine id>:<pid namespace>`, the CLI's name for the process ids of this host.
fn pid_domain() -> anyhow::Result<String> {
  let machine = fs::read_to_string("/etc/machine-id").context("reading /etc/machine-id")?;
  Ok(format!("linux:{}:{}", machine.trim(), pid_namespace()?))
}

/// This process's pid namespace, named as the kernel names it: `pid:[<inode>]`.
fn pid_namespace() -> anyhow::Result<String> {
  let link = fs::read_link("/proc/self/ns/pid").context("reading the pid namespace")?;
  Ok(link.to_string_lossy().into_owned())
}

/// The parsed `/proc/<pid>/stat` of the process `pid`. `None` when the process has no stat file, which means it has ended.
fn stat_fields(pid: u32) -> anyhow::Result<Option<StatFields>> {
  let text = match proc_identity::read_stat_text(pid) {
    Ok(text) => text,
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
    Err(error) => return Err(error).with_context(|| format!("reading the stat of process {pid}")),
  };
  let fields = proc_identity::parse_stat_fields(&text)
    .map_err(|error| anyhow::anyhow!("the stat of process {pid} {error}"))?;
  Ok(Some(fields))
}

/// The start time of the process `pid`, in the clock ticks since boot that the CLI's record names.
pub(super) fn process_start_of(pid: u32) -> anyhow::Result<String> {
  let fields = stat_fields(pid)?.with_context(|| format!("process {pid} has no stat file"))?;
  Ok(fields.start_tick.to_string())
}

/// Whether the process `pid` is running with the start time `proc_start`. A process that has exited, or one that is a
/// zombie, is not alive; a pid reused by another process has another start time.
fn is_alive(pid: u32, proc_start: &str) -> anyhow::Result<bool> {
  let Some(fields) = stat_fields(pid)? else { return Ok(false) };
  Ok(!fields.has_ended() && fields.start_tick.to_string() == proc_start)
}
