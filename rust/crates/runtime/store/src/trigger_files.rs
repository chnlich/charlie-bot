//! The trigger-file walk shared by sidebar probes and trigger readers. Its three stat-keyed memos hold 1024 parsed
//! files, 1024 directory verdicts, and 4096 walks. A memo keeps an entry only for a signature that is settled, meaning
//! its mtime is older than the clock window (see `FileSignature::is_settled`), so a same-tick change is read again.
//! This module also owns the trigger record and its file: the record type, the one read and the one write.
//!
//! A trigger that has not ended is a file in the session's `triggers` directory. The write that ends it (fired or
//! cancelled) saves it in place and then renames it into the `ended` subdirectory, so the pending-trigger walk reads
//! only live waits. The rename is atomic: a process killed between the two steps leaves one ended file at the top,
//! which every reader takes by its status and [`move_ended_triggers`] moves later. Files only move from the top to
//! `ended`, so a reader that lists the top first and `ended` second sees each record at least once.

use std::collections::BTreeMap;
#[cfg(test)]
use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::{self, DirEntry, Metadata};
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::Context;
use charliebot_core::fsutil;
use charliebot_core::memo::BoundedMemo;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::layout;
use crate::lock::lock;
use crate::metadata::{MetadataReadError, UtcDateTime, read_metadata_value};
use crate::read_memos::{FileSignature, StatSignatureMemo, clock_ns};

/// The subdirectory of a trigger directory that holds the ended trigger files.
const ENDED_DIR_NAME: &str = "ended";
/// A pending-trigger walk that takes this long is logged with its file count.
const SLOW_TRIGGER_SCAN: Duration = Duration::from_secs(1);

const TRIGGER_META_MEMO_LIMIT: usize = 1024;
const TRIGGER_STATE_VERDICT_LIMIT: usize = 1024;
const TRIGGER_WALK_MEMO_LIMIT: usize = 4096;

type TriggerWalkMemo = StatSignatureMemo<(PathBuf, u32), Arc<Vec<(PathBuf, Metadata)>>>;
type TriggerMetaMemo = StatSignatureMemo<PathBuf, Arc<Value>>;
type TriggerStateMemo = BoundedMemo<PathBuf, (FileSignature, TriggerStateCounts)>;

static TRIGGER_WALKS: OnceLock<Mutex<TriggerWalkMemo>> = OnceLock::new();
static TRIGGER_META: OnceLock<Mutex<TriggerMetaMemo>> = OnceLock::new();
static TRIGGER_STATES: OnceLock<Mutex<TriggerStateMemo>> = OnceLock::new();

fn trigger_walks() -> &'static Mutex<TriggerWalkMemo> {
  TRIGGER_WALKS.get_or_init(|| Mutex::new(StatSignatureMemo::new(TRIGGER_WALK_MEMO_LIMIT)))
}

fn trigger_meta() -> &'static Mutex<TriggerMetaMemo> {
  TRIGGER_META.get_or_init(|| Mutex::new(StatSignatureMemo::new(TRIGGER_META_MEMO_LIMIT)))
}

fn trigger_states() -> &'static Mutex<TriggerStateMemo> {
  TRIGGER_STATES.get_or_init(|| Mutex::new(BoundedMemo::new(TRIGGER_STATE_VERDICT_LIMIT)))
}

#[cfg(test)]
#[derive(Default)]
struct TriggerWork {
  walks: usize,
  file_reads: usize,
}

#[cfg(test)]
static TRIGGER_WORK: OnceLock<Mutex<HashMap<PathBuf, TriggerWork>>> = OnceLock::new();

#[cfg(test)]
fn record_trigger_work(path: &Path, walk: bool) {
  let mut work = TRIGGER_WORK.get_or_init(Default::default).lock().unwrap();
  let work = work.entry(path.to_path_buf()).or_default();
  if walk {
    work.walks += 1;
  } else {
    work.file_reads += 1;
  }
}

#[cfg(test)]
fn trigger_work(path: &Path) -> (usize, usize) {
  let work = TRIGGER_WORK.get_or_init(Default::default).lock().unwrap();
  work.get(path).map_or((0, 0), |work| (work.walks, work.file_reads))
}

/// Return every regular `*.json` file at the top of a trigger directory, which holds every trigger that has not ended, with the stat from the directory walk, sorted by file name.
///
/// The sort gives an unchanged directory the same order on every poll. A trigger file that vanishes between the
/// directory read and its stat is skipped. Errors opening or scanning the directory are returned to the caller.
pub fn iter_trigger_file_stats(
  triggers_dir: impl AsRef<Path>,
) -> std::io::Result<Vec<(PathBuf, Metadata)>> {
  let triggers_dir = triggers_dir.as_ref();
  let observed_ns = clock_ns();
  let dir_stat = fs::metadata(triggers_dir)?;
  iter_trigger_file_stats_at(triggers_dir, &dir_stat, observed_ns)
    .map(|files| files.as_ref().clone())
}

/// Every trigger file of a trigger directory, ended ones included, sorted by file name. A missing directory has none.
/// A file that moves into `ended` while the two directories are listed appears once.
pub fn iter_trigger_record_stats(
  triggers_dir: impl AsRef<Path>,
) -> std::io::Result<Vec<(PathBuf, Metadata)>> {
  let triggers_dir = triggers_dir.as_ref();
  let list = |dir: &Path| match iter_trigger_file_stats(dir) {
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(Vec::new()),
    listed => listed,
  };
  let mut records = BTreeMap::<OsString, (PathBuf, Metadata)>::new();
  for (path, metadata) in list(triggers_dir)? {
    records.insert(path.file_name().unwrap_or_default().to_owned(), (path, metadata));
  }
  for (path, metadata) in list(&triggers_dir.join(ENDED_DIR_NAME))? {
    records.entry(path.file_name().unwrap_or_default().to_owned()).or_insert((path, metadata));
  }
  Ok(records.into_values().collect())
}

/// Read every trigger record of a trigger directory, ended ones included, in file-name order. A missing directory has
/// no records. An unreadable directory or record is an error.
pub fn read_trigger_files(triggers_dir: impl AsRef<Path>) -> anyhow::Result<Vec<PendingTrigger>> {
  let triggers_dir = triggers_dir.as_ref();
  read_records(triggers_dir, iter_trigger_record_stats(triggers_dir))
}

/// [`read_trigger_files`] for a caller that wants only pending triggers: it leaves the `ended` directory unread. The
/// result can still hold an ended record that is not moved yet, so the caller checks the status.
pub fn read_top_trigger_files(
  triggers_dir: impl AsRef<Path>,
) -> anyhow::Result<Vec<PendingTrigger>> {
  let triggers_dir = triggers_dir.as_ref();
  match iter_trigger_file_stats(triggers_dir) {
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(Vec::new()),
    files => read_records(triggers_dir, files),
  }
}

fn read_records(
  triggers_dir: &Path,
  files: std::io::Result<Vec<(PathBuf, Metadata)>>,
) -> anyhow::Result<Vec<PendingTrigger>> {
  let files = files.with_context(|| format!("read {}", triggers_dir.display()))?;
  files.iter().map(|(path, _)| read_trigger(path)).collect()
}

/// The log event of a failed move into `ended`: of one file after the write that ended it, or of one directory in the
/// startup move.
pub const ENDED_MOVE_FAILED_EVENT: &str = "ended_trigger_move_failed";

/// Move one ended trigger file into the `ended` directory beside it.
fn move_to_ended(path: &Path) -> std::io::Result<()> {
  let ended = path.parent().expect("trigger file path has a parent").join(ENDED_DIR_NAME);
  fs::create_dir_all(&ended)?;
  fs::rename(path, ended.join(path.file_name().expect("trigger file path has a name")))
}

/// Move every fired or cancelled trigger file at the top of `triggers_dir` into `ended`, and return how many moved. A
/// file that does not read as JSON with an ended status stays. A missing directory has nothing to move.
pub fn move_ended_triggers(triggers_dir: &Path) -> std::io::Result<usize> {
  let files = match iter_trigger_file_stats(triggers_dir) {
    Ok(files) => files,
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(0),
    Err(error) => return Err(error),
  };
  let mut moved = 0;
  for (path, _) in files {
    let Ok(value) = read_metadata_value(&path) else { continue };
    let status = TriggerStatus::deserialize(&value["status"]);
    if !matches!(status, Ok(TriggerStatus::Fired | TriggerStatus::Cancelled)) {
      continue;
    }
    match move_to_ended(&path) {
      Ok(()) => moved += 1,
      // The write that ended the trigger moved it first.
      Err(error) if error.kind() == ErrorKind::NotFound => {}
      Err(error) => return Err(error),
    }
  }
  Ok(moved)
}

/// The walk of `triggers_dir`, memoized on its directory signature. `observed_ns` is the clock reading taken before
/// `dir_stat`, which decides whether the walk may be memoized.
fn iter_trigger_file_stats_at(
  triggers_dir: &Path,
  dir_stat: &Metadata,
  observed_ns: i128,
) -> std::io::Result<Arc<Vec<(PathBuf, Metadata)>>> {
  let key = (triggers_dir.to_path_buf(), dir_stat.mode());
  let signature = FileSignature::from_metadata(dir_stat);
  if let Some(files) = lock(trigger_walks(), "trigger walk memo mutex").fresh(&key, signature) {
    return Ok(files);
  }
  let mut entries = fs::read_dir(triggers_dir)?.collect::<std::io::Result<Vec<_>>>()?;
  entries.sort_by_key(DirEntry::file_name);
  let mut files = Vec::new();
  for entry in entries {
    if !entry.file_name().to_string_lossy().ends_with(".json") {
      continue;
    }
    let path = entry.path();
    let metadata = match fs::metadata(&path) {
      Ok(metadata) if metadata.is_file() => metadata,
      Ok(_) => continue,
      Err(error) if error.kind() == ErrorKind::NotFound => continue,
      Err(error) => return Err(error),
    };
    files.push((path, metadata));
  }
  #[cfg(test)]
  record_trigger_work(triggers_dir, true);
  let files = Arc::new(files);
  if signature.is_settled(observed_ns) {
    lock(trigger_walks(), "trigger walk memo mutex").record(key, signature, Arc::clone(&files));
  }
  Ok(files)
}

/// The pending-trigger verdict of one trigger directory, computed in one walk and memoized on the directory
/// signature.
#[derive(Clone, Copy, Default)]
struct TriggerStateCounts {
  /// Every pending trigger in the directory.
  count: usize,
  /// The earliest parseable fire time among them.
  next: Option<UtcDateTime>,
  /// The pending triggers the sidebar reports: each one that is not only a login watch.
  sidebar_count: usize,
}

/// Whether a pending trigger counts toward the sidebar's pending-trigger state: it does unless every watched target
/// is a login row. A login watch's ask derives from the watched rows, so the watch itself stays out of the count the
/// sidebar bell reads. A trigger with no watch targets — a pure delay or a `--cmd` wrapper — always counts, and so
/// does a record that does not read as a trigger.
fn counts_toward_sidebar(trigger: &Value) -> bool {
  let Ok(trigger) = PendingTrigger::deserialize(trigger) else {
    return true;
  };
  trigger.watch_targets.is_empty()
    || trigger.watch_targets.iter().any(|target| !matches!(target, WatchTarget::Login { .. }))
}

/// Return the pending trigger count and earliest parseable fire time for a trigger directory.
pub fn pending_trigger_state(triggers_dir: impl AsRef<Path>) -> (usize, Option<UtcDateTime>) {
  let counts = trigger_state_counts(triggers_dir.as_ref());
  (counts.count, counts.next)
}

/// Return the pending trigger count and earliest parseable fire time that the sidebar reports for a trigger
/// directory: the count skips a trigger whose watched targets are all login rows, while the fire time stays the
/// earliest of every pending trigger, so the trigger tray's change detection still sees a login watch come and go.
/// The session detail keeps reading [`pending_trigger_state`], which counts every pending trigger.
pub fn sidebar_trigger_state(triggers_dir: impl AsRef<Path>) -> (usize, Option<UtcDateTime>) {
  let counts = trigger_state_counts(triggers_dir.as_ref());
  (counts.sidebar_count, counts.next)
}

/// The memoized pending-trigger scan of one trigger directory.
fn trigger_state_counts(triggers_dir: &Path) -> TriggerStateCounts {
  let observed_ns = clock_ns();
  let dir_stat = match fs::metadata(triggers_dir) {
    Ok(metadata) => metadata,
    Err(error) if error.kind() == ErrorKind::NotFound => return TriggerStateCounts::default(),
    Err(error) => {
      tracing::debug!(path = %triggers_dir.display(), error = %error, "trigger_directory_read_failed");
      return TriggerStateCounts::default();
    }
  };
  let dir_signature = FileSignature::from_metadata(&dir_stat);
  let dir_key = triggers_dir.to_path_buf();
  if let Some((signature, counts)) =
    lock(trigger_states(), "trigger verdict memo mutex").get(&dir_key)
    && signature == dir_signature
  {
    return counts;
  }
  let started = Instant::now();
  let trigger_files = match iter_trigger_file_stats_at(triggers_dir, &dir_stat, observed_ns) {
    Ok(files) => files,
    Err(error) if error.kind() == ErrorKind::NotFound => return TriggerStateCounts::default(),
    Err(error) => {
      tracing::debug!(path = %triggers_dir.display(), error = %error, "trigger_directory_read_failed");
      return TriggerStateCounts::default();
    }
  };
  let mut counts = TriggerStateCounts::default();
  for (path, metadata) in trigger_files.iter() {
    let signature = FileSignature::from_metadata(metadata);
    let cached = lock(trigger_meta(), "trigger metadata memo mutex").fresh(path, signature);
    let trigger = if let Some(cached) = cached {
      cached
    } else {
      #[cfg(test)]
      record_trigger_work(triggers_dir, false);
      let trigger = match read_metadata_value(path) {
        Ok(trigger) => Arc::new(trigger),
        Err(error) => {
          tracing::debug!(path = %path.display(), error = %error, "trigger_meta_read_failed");
          continue;
        }
      };
      if signature.is_settled(observed_ns) {
        lock(trigger_meta(), "trigger metadata memo mutex").record(
          path.clone(),
          signature,
          Arc::clone(&trigger),
        );
      }
      trigger
    };
    if trigger.get("status").and_then(Value::as_str) != Some("pending") {
      continue;
    }
    counts.count += 1;
    if counts_toward_sidebar(&trigger) {
      counts.sidebar_count += 1;
    }
    if let Some(fire_at) = trigger.get(FIRE_AT_FIELD).and_then(Value::as_str)
      && let Ok(parsed) = UtcDateTime::parse(fire_at)
    {
      counts.next = Some(counts.next.map_or(parsed, |current: UtcDateTime| current.min(parsed)));
    }
  }
  let elapsed = started.elapsed();
  if elapsed >= SLOW_TRIGGER_SCAN {
    tracing::info!(
      path = %triggers_dir.display(),
      files = trigger_files.len(),
      elapsed_ms = elapsed.as_millis() as u64,
      "trigger_scan_slow"
    );
  }
  if dir_signature.is_settled(observed_ns) {
    lock(trigger_states(), "trigger verdict memo mutex").store(dir_key, (dir_signature, counts));
  }
  counts
}

/// Internal idle checks share the trigger codec and recovery walk. Only ordinary triggers
/// use the .json directory listing read by wake checks, quotas and the sidebar.
pub const IDLE_CHECK_PREFIX: &str = "idle-check-";
pub const IDLE_CHECK_FILE: &str = "pending-wake.idle";

/// The trigger file of one trigger id, under the session directory's trigger directory.
pub fn trigger_path(session_dir: &Path, trigger_id: &str) -> PathBuf {
  let dir = layout::triggers_dir(session_dir);
  if trigger_id.starts_with(IDLE_CHECK_PREFIX) {
    dir.join(IDLE_CHECK_FILE)
  } else {
    dir.join(format!("{trigger_id}.json"))
  }
}

/// `read` at `path`, or, for a file that is no longer there, at the `ended` directory beside it. A file in neither
/// place gives the first error.
fn read_here_or_ended<T>(
  path: &Path,
  read: impl Fn(&Path) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
  let missing = |error: &anyhow::Error| {
    error.downcast_ref::<std::io::Error>().is_some_and(|io| io.kind() == ErrorKind::NotFound)
  };
  let first = read(path);
  match (&first, path.parent(), path.file_name()) {
    (Err(error), Some(parent), Some(name)) if missing(error) => {
      match read(&parent.join(ENDED_DIR_NAME).join(name)) {
        Err(error) if missing(&error) => first,
        ended => ended,
      }
    }
    _ => first,
  }
}

/// The trigger file at `path` as its JSON value, for a reader that must not require every record field. A file that
/// ended since its path was built is read from `ended`.
pub fn read_trigger_value(path: &Path) -> anyhow::Result<Value> {
  read_here_or_ended(path, |path| {
    read_metadata_value(path).map_err(|error| match error {
      MetadataReadError::Io(io) => io.into(),
      other => other.into(),
    })
  })
}

/// The trigger file at `path`, or at `ended` beside it, as its trigger record. A missing file fails the read with the io error, and a file
/// that does not decode into a record fails with the parse error. Each error carries the read's or the parse's context.
pub fn read_trigger(path: &Path) -> anyhow::Result<PendingTrigger> {
  read_here_or_ended(path, read_trigger_at)
}

fn read_trigger_at(path: &Path) -> anyhow::Result<PendingTrigger> {
  charliebot_core::read_tally::note(path);
  fsutil::read_json_replaced(path, |text| {
    serde_json::from_str(text).with_context(|| format!("parse {}", path.display()))
  })
  .map_err(|error| {
    if error.is::<std::io::Error>() {
      error.context(format!("read {}", path.display()))
    } else {
      error
    }
  })
}

/// Write one trigger record to its file under the session directory's trigger directory, replacing the file, and
/// mark the session's sidebar stale. The file is JSON indented by two spaces, with no trailing newline. An ended trigger
/// then moves into `ended`; a failed move is logged, since the record is already saved.
pub fn write_trigger(session_dir: &Path, trigger: &PendingTrigger) -> anyhow::Result<()> {
  let path = trigger_path(session_dir, &trigger.id);
  let parent = path.parent().expect("trigger file path has a parent");
  fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
  let text = serde_json::to_string_pretty(trigger).context("serialize trigger")?;
  // A move separates the record from its recovery siblings. Keep the original rename for
  // that write so ext4 starts the data flush before the record leaves this directory.
  let moving =
    trigger.status != TriggerStatus::Pending && !trigger.id.starts_with(IDLE_CHECK_PREFIX);
  let publish = if moving { fsutil::atomic_write_text_renamed } else { fsutil::atomic_write_text };
  publish(&path, &text).with_context(|| format!("publish {}", path.display()))?;
  if trigger.status == TriggerStatus::Pending {
    crate::pending_trigger_sessions::note_pending(session_dir);
  }
  if moving && let Err(error) = move_to_ended(&path) {
    tracing::warn!(path = %path.display(), error = %error, "{ENDED_MOVE_FAILED_EVENT}");
  }
  crate::sidebar_state::mark_sidebar_dirty(&trigger.session_id);
  Ok(())
}

/// A trigger status, stored as its string value.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TriggerStatus {
  #[default]
  Pending,
  Fired,
  Cancelled,
}

/// The `kind` tags of the watched-target variants. The request validator and the CLI build the same tags from these.
///
/// A `WatchTarget` variant repeats its tag in `serde(rename)`, because that attribute takes a string literal.
pub const LOCAL_PID_KIND: &str = "local_pid";
pub const REMOTE_PID_KIND: &str = "remote_pid";
pub const SLURM_JOB_KIND: &str = "slurm_job";
pub const LOGIN_KIND: &str = "login";

/// A tagged watched target. The discriminator and field order match the stored file format.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "kind")]
pub enum WatchTarget {
  #[serde(rename = "local_pid")]
  LocalPid {
    pid: i64,
    #[serde(default)]
    exit_file: Option<String>,
    #[serde(default)]
    log: Option<String>,
    /// The process's start tick, recorded for a `--cmd` wrapper. Cancelling the trigger checks it before ending the
    /// wrapper's process group, so a reused PID is never signalled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pid_start: Option<String>,
  },
  #[serde(rename = "remote_pid")]
  RemotePid {
    host: String,
    pid: i64,
    #[serde(default)]
    exit_file: Option<String>,
    #[serde(default)]
    log: Option<String>,
    /// The remote process's start tick, recorded for a `--cmd` wrapper. See `LocalPid::pid_start`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pid_start: Option<String>,
  },
  #[serde(rename = "slurm_job")]
  SlurmJob {
    #[serde(default)]
    host: Option<String>,
    job_id: i64,
  },
  /// A `host_auth.browser_logins` row whose recovery wakes the trigger.
  #[serde(rename = "login")]
  Login {
    /// The row's `name`.
    name: String,
  },
  /// The tests of one GitHub pull request or commit. A server that does not know this kind fails to read only the
  /// file that holds it, and keeps every other trigger.
  #[serde(rename = "github_tests")]
  GithubTests {
    /// `owner/repo`.
    repo: String,
    #[serde(flatten)]
    at: GithubRef,
  },
}

/// Which tests of a repository a `github_tests` target watches.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum GithubRef {
  /// A pull request number: the newest head at each read.
  Pull(u64),
  /// A full 40-character commit id.
  Commit(String),
}

impl GithubRef {
  /// `owner/repo#12` or `owner/repo@<sha>`, the spelling `--watch` takes and a wake names.
  pub fn label(&self, repo: &str) -> String {
    match self {
      Self::Pull(number) => format!("{repo}#{number}"),
      Self::Commit(sha) => format!("{repo}@{sha}"),
    }
  }

  /// Why `repo` and this reference cannot name a GitHub commit, or `None`. Both go into request paths.
  pub fn refusal(&self, repo: &str) -> Option<String> {
    let part = |text: &str| {
      !matches!(text, "" | "." | "..")
        && text.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    };
    if !repo.split_once('/').is_some_and(|(owner, name)| part(owner) && part(name)) {
      return Some(format!("{repo:?} does not name a repository as owner/repo"));
    }
    match self {
      Self::Pull(0) => Some("a pull request number is positive".to_string()),
      Self::Commit(sha) if sha.len() != 40 || !sha.chars().all(|c| c.is_ascii_hexdigit()) => Some(
        format!("{sha:?} is not a full commit id: give all 40 characters (git rev-parse {sha})"),
      ),
      Self::Pull(_) | Self::Commit(_) => None,
    }
  }
}

/// The watched target's key for the file whose exit ends the watch. The `WatchTarget` serializer writes the key from
/// the struct's field name, and the trigger body model and the `session trigger` command name it with this const.
pub const EXIT_FILE_FIELD: &str = "exit_file";

/// The trigger record's key for its UTC fire deadline. The record's serializer writes the key from the field name, and
/// a hand read of the file names it with this const.
pub const FIRE_AT_FIELD: &str = "fire_at";

/// One durable pending, fired, or cancelled trigger.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct PendingTrigger {
  /// The trigger's UUID and scheduled-input identity.
  #[serde(default = "fresh_uuid")]
  pub id: String,
  /// The session that receives the scheduled input.
  pub session_id: String,
  /// The UTC deadline.
  pub fire_at: UtcDateTime,
  /// The short wake label.
  pub message: String,
  /// The trigger creation time.
  #[serde(default = "UtcDateTime::now")]
  pub created_at: UtcDateTime,
  /// The durable trigger state.
  #[serde(default)]
  pub status: TriggerStatus,
  /// The UTC time the trigger was fired.
  #[serde(default)]
  pub fired_at: Option<UtcDateTime>,
  /// Every process or job the trigger watches.
  #[serde(default)]
  pub watch_targets: Vec<WatchTarget>,
  /// The fire result or delivery refusal.
  #[serde(default)]
  pub fire_reason: Option<String>,
  /// The UTC time of each liveness check that renewed the watch instead of waking the session. A trigger that was
  /// never renewed keeps the key out of its file.
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub renewed_at: Vec<UtcDateTime>,
  /// The delegate request body the trigger starts as its session's agent when the watched command exits 0, or `None`
  /// for a trigger that only wakes. A release that does not know the field reads the file and fires the wake, which
  /// starts nothing.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub delegate: Option<serde_json::Value>,
  /// The UTC time the trigger's delegate start was claimed. The claim and a cancel share the record lock, so a
  /// claimed start is never cancelled halfway; a trigger that was never claimed keeps the key out of its file.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub delegate_claimed_at: Option<UtcDateTime>,
}

/// The trigger UUID of a record that carries none, as the record's model default does.
pub fn fresh_uuid() -> String {
  Uuid::new_v4().to_string()
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::fs::{File, FileTimes};
  use std::time::SystemTime;

  #[test]
  fn lists_json_files_and_skips_non_files() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("pending.json"), "{} ").unwrap();
    fs::write(root.path().join("ignored.txt"), "{} ").unwrap();
    fs::create_dir(root.path().join("directory.json")).unwrap();

    let files = iter_trigger_file_stats(root.path()).unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].0.file_name().unwrap(), "pending.json");
    assert!(files[0].1.is_file());
  }

  #[test]
  fn walk_returns_trigger_files_sorted_by_name() {
    let root = tempfile::tempdir().unwrap();
    for name in ["e.json", "b.json", "h.json", "a.json", "g.json", "c.json", "f.json", "d.json"] {
      fs::write(root.path().join(name), "{}").unwrap();
    }

    let walked: Vec<String> = iter_trigger_file_stats(root.path())
      .unwrap()
      .iter()
      .map(|(path, _)| path.file_name().unwrap().to_string_lossy().into_owned())
      .collect();
    assert_eq!(
      walked,
      ["a.json", "b.json", "c.json", "d.json", "e.json", "f.json", "g.json", "h.json"]
    );
  }

  #[test]
  fn directory_scan_errors_are_returned() {
    let root = tempfile::tempdir().unwrap();
    let missing = root.path().join("missing");
    assert_eq!(iter_trigger_file_stats(&missing).unwrap_err().kind(), ErrorKind::NotFound);
  }

  #[test]
  fn pending_trigger_scan_hits_directory_and_file_signature_memos() {
    let root = tempfile::tempdir().unwrap();
    let triggers = root.path().join("triggers");
    fs::create_dir(&triggers).unwrap();
    let path = triggers.join("pending.json");
    fs::write(&path, r#"{"status":"pending","fire_at":"2026-01-01T00:00:00Z"}"#).unwrap();
    // The memos keep only settled signatures, so the fixture's mtimes move a minute back, past the clock window.
    let settled = SystemTime::now() - Duration::from_secs(60);
    for settled_path in [&triggers, &path] {
      File::open(settled_path).unwrap().set_times(FileTimes::new().set_modified(settled)).unwrap();
    }

    assert_eq!(pending_trigger_state(&triggers).0, 1);
    assert_eq!(trigger_work(&triggers), (1, 1));
    assert_eq!(pending_trigger_state(&triggers).0, 1);
    assert_eq!(trigger_work(&triggers), (1, 1));

    let replacement = triggers.join("replacement.json");
    fs::write(&replacement, r#"{"status":"complete"}"#).unwrap();
    fs::rename(replacement, &path).unwrap();
    assert_eq!(pending_trigger_state(&triggers).0, 0);
    assert_eq!(trigger_work(&triggers), (2, 2));
  }

  /// The typed read and the write round-trip the record: the write's bytes are the record's pretty serialization,
  /// and the read returns the record.
  #[test]
  fn write_trigger_and_read_trigger_round_trip_the_record() {
    let root = tempfile::tempdir().unwrap();
    let trigger = PendingTrigger {
      delegate: None,
      delegate_claimed_at: None,
      id: "4f8a54e4-0996-4f9c-9cfc-61da5cda0413".to_string(),
      session_id: "session".to_string(),
      fire_at: UtcDateTime::parse("2026-10-29T01:01:08.835152Z").unwrap(),
      message: "wake".to_string(),
      created_at: UtcDateTime::parse("2026-10-28T21:01:08.838040Z").unwrap(),
      status: TriggerStatus::Pending,
      fired_at: None,
      watch_targets: vec![WatchTarget::LocalPid {
        pid: 42,
        exit_file: Some("exit".to_string()),
        log: None,
        pid_start: None,
      }],
      fire_reason: None,
      renewed_at: Vec::new(),
    };
    write_trigger(root.path(), &trigger).unwrap();
    let path = trigger_path(root.path(), &trigger.id);
    assert_eq!(fs::read_to_string(&path).unwrap(), serde_json::to_string_pretty(&trigger).unwrap());
    let loaded = read_trigger(&path).unwrap();
    assert_eq!(loaded, trigger);

    let bad = root.path().join("bad.json");
    fs::write(&bad, "{\"status\": \"pending\",\n").unwrap();
    let error = read_trigger(&bad).unwrap_err().to_string();
    assert!(error.starts_with("parse "), "{error}");
    assert!(matches!(read_trigger(&path.with_extension("absent")).unwrap_err().to_string(),
      text if text.starts_with("read ")));
  }

  /// The sidebar's pending-trigger count skips a trigger whose watched targets are all login rows: the row's derived
  /// ask covers it, so one expired login lights no bell in every session that waits on it. The reported fire time
  /// stays the earliest of every pending trigger, so the trigger tray's change detection still sees a login watch
  /// come and go. The full count still sees every pending trigger.
  #[test]
  fn the_sidebar_count_skips_login_only_watches() {
    let root = tempfile::tempdir().unwrap();
    // A pending trigger record with the given fire day and watch targets.
    let record = |day: &str, targets: &str| {
      format!(
        r#"{{"session_id":"s","fire_at":"2026-01-{day}T00:00:00Z","message":"m","status":"pending","watch_targets":{targets}}}"#
      )
    };
    let write = |dir: &Path, name: &str, body: &str| {
      fs::create_dir_all(dir).unwrap();
      fs::write(dir.join(name), body).unwrap();
    };
    let login_only = root.path().join("login-only");
    write(&login_only, "a.json", &record("01", r#"[{"kind":"login","name":"rancher"}]"#));
    write(
      &login_only,
      "b.json",
      &record("02", r#"[{"kind":"login","name":"okta"},{"kind":"login","name":"rancher"}]"#),
    );

    let one_each = root.path().join("one-each");
    write(&one_each, "pid.json", &record("02", r#"[{"kind":"local_pid","pid":42}]"#));
    write(&one_each, "login.json", &record("01", r#"[{"kind":"login","name":"rancher"}]"#));

    let mixed = root.path().join("mixed");
    write(&mixed, "login.json", &record("01", r#"[{"kind":"login","name":"rancher"}]"#));
    write(&mixed, "pid.json", &record("02", r#"[{"kind":"local_pid","pid":42}]"#));
    write(&mixed, "delay.json", &record("03", "[]"));
    write(
      &mixed,
      "both.json",
      &record("04", r#"[{"kind":"login","name":"okta"},{"kind":"local_pid","pid":43}]"#),
    );
    write(
      &mixed,
      "fired.json",
      r#"{"session_id":"s","fire_at":"2026-01-01T00:00:00Z","message":"m","status":"fired","watch_targets":[{"kind":"login","name":"okta"}]}"#,
    );

    let at = |day: &str| UtcDateTime::parse(&format!("2026-01-{day}T00:00:00Z")).unwrap();
    assert_eq!(pending_trigger_state(&login_only), (2, Some(at("01"))));
    assert_eq!(
      sidebar_trigger_state(&login_only),
      (0, Some(at("01"))),
      "login-only watches light no bell, and the fire time still sees them"
    );

    assert_eq!(
      sidebar_trigger_state(&one_each),
      (1, Some(at("01"))),
      "one pid watch counts; the login watch's earlier fire time still reports"
    );

    assert_eq!(pending_trigger_state(&mixed).0, 4, "the fired record stays out of both counts");
    assert_eq!(
      sidebar_trigger_state(&mixed),
      (3, Some(at("01"))),
      "the pid watch, the empty-target delay and the mixed watch count; the login watch does not"
    );
  }

  /// Every reader answers the same for an ended record saved at the top (the older layout, and a kill between the save
  /// and the move) and for one in `ended`, and the top-level walk, which an older release also runs, never sees a moved
  /// record.
  #[test]
  fn moving_ended_triggers_changes_no_reader_result() {
    let root = tempfile::tempdir().unwrap();
    let triggers = layout::triggers_dir(root.path());
    fs::create_dir(&triggers).unwrap();
    let ids = ["a-pending", "b-fired", "c-cancelled"];
    let statuses = [TriggerStatus::Pending, TriggerStatus::Fired, TriggerStatus::Cancelled];
    for (id, status) in ids.iter().zip(statuses) {
      let record = serde_json::json!({
        "id": id, "session_id": "s", "fire_at": "2026-01-01T00:00:00Z", "message": "m", "status": status,
        "created_at": "2026-01-01T00:00:00Z",
      });
      fs::write(triggers.join(format!("{id}.json")), record.to_string()).unwrap();
    }
    let answers = || {
      (
        read_trigger_files(&triggers).unwrap(),
        ids.map(|id| read_trigger(&trigger_path(root.path(), id)).unwrap()),
        ids.map(|id| read_trigger_value(&trigger_path(root.path(), id)).unwrap()),
        pending_trigger_state(&triggers),
        sidebar_trigger_state(&triggers),
      )
    };
    let top = || {
      let files = iter_trigger_file_stats(&triggers).unwrap();
      files.iter().map(|(path, _)| path.file_stem().unwrap().to_owned()).collect::<Vec<_>>()
    };
    let before = answers();

    assert_eq!(move_ended_triggers(&triggers).unwrap(), 2);
    assert_eq!(answers(), before);
    assert_eq!(top(), ["a-pending"]);
    assert_eq!(move_ended_triggers(&triggers).unwrap(), 0);

    // The write that ends a trigger moves it, and the record stays readable once.
    let mut fired = read_trigger(&trigger_path(root.path(), "a-pending")).unwrap();
    fired.status = TriggerStatus::Fired;
    fsutil::clear_synced_write_steps();
    write_trigger(root.path(), &fired).unwrap();
    assert!(!fsutil::synced_write_steps().contains(&"exchange"));
    assert!(top().is_empty());
    assert_eq!(read_trigger(&trigger_path(root.path(), "a-pending")).unwrap(), fired);
    assert_eq!(read_trigger_files(&triggers).unwrap().len(), 3);
    assert_eq!(pending_trigger_state(&triggers).0, 0);
  }

  /// A rename that lands in the clock tick of a memoized signature leaves the directory's (mtime, size) as it was, on a
  /// kernel whose file clock is coarse. The memo must not answer from the older verdict then. The test restores the
  /// directory's mtime after the rename, which is the signature such a tick gives both changes.
  #[test]
  fn a_change_in_the_memoized_clock_tick_is_read_again() {
    let root = tempfile::tempdir().unwrap();
    let triggers = root.path().join("triggers");
    fs::create_dir(&triggers).unwrap();
    let path = triggers.join("pending.json");
    fs::write(&path, r#"{"status":"pending"}"#).unwrap();
    assert_eq!(pending_trigger_state(&triggers).0, 1);

    let tick = fs::metadata(&triggers).unwrap().modified().unwrap();
    let replacement = triggers.join("replacement.json");
    fs::write(&replacement, r#"{"status":"complete"}"#).unwrap();
    fs::rename(replacement, &path).unwrap();
    File::open(&triggers).unwrap().set_times(FileTimes::new().set_modified(tick)).unwrap();

    assert_eq!(pending_trigger_state(&triggers).0, 0);
  }
}
