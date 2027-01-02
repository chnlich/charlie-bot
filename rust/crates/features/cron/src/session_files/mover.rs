//! One run of the move: select, search references, then move one session after the other.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use charliebot_core::config::{CharlieBotConfig, SESSIONS_DIR_NAME};
use charliebot_core::deadline::{Clock, Deadline, SystemClock};
use charliebot_core::home::RUN_STATE_DIR_NAME;
use charliebot_core::switch_sign;
use chrono::{DateTime, Duration, Utc};
use nix::fcntl::{Flock, FlockArg};

use super::config::{NAME, SessionFilesConfig, SessionFilesSettings};
use super::free_space::free_bytes;
use super::references::keep_referenced;
use super::select::{self, Movable, Plan, PlannedSession};
use super::snapshots::{Repository, discard_copy};
use crate::backup::config::{BackupConfig, ResticSettings};

/// The longest one run goes on, from when it holds the switch sign, before it stops at the next session. A release
/// switch waits that long, plus the one session in progress.
const RUN_DEADLINE_SECONDS: u64 = 2400;
/// The directory of the run records under the profile home.
const RECORDS_DIR_NAME: &str = "session-files";
/// The file in a session directory that says what moved.
const MOVED_FILE_NAME: &str = "moved_files.md";
const GB: u64 = 1_000_000_000;

/// The settings of the move and the restic settings of its repository, with the `backup` section's authentication.
/// Refused while a `session_files` key is unset.
pub fn load_settings(cfg: &CharlieBotConfig) -> Result<(SessionFilesSettings, ResticSettings)> {
  let settings = cfg.section::<SessionFilesConfig>(NAME).settings(&cfg.charliebot_home)?;
  let mut backup = cfg.section::<BackupConfig>(crate::backup::config::NAME).clone();
  if backup.repository.is_some()
    && backup.settings(&cfg.charliebot_home)?.repository == settings.repository
  {
    bail!("session_files.repository is the backup repository; the move needs its own");
  }
  backup.repository = Some(settings.repository.clone());
  let restic = backup.settings(&cfg.charliebot_home)?;
  Ok((settings, restic))
}

/// The directory for the file list and the fetched copy of the move and the restore, under the home's run state. It is
/// on the file system of the sessions.
pub(super) fn scratch_dir(home: &Path) -> PathBuf {
  home.join(RUN_STATE_DIR_NAME).join(RECORDS_DIR_NAME)
}

/// The flock that keeps one move or restore of this home at a time.
pub(super) fn lock(home: &Path) -> Result<Flock<File>> {
  let dir = home.join(RUN_STATE_DIR_NAME);
  fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
  let path = dir.join("session-files.lock");
  let file = OpenOptions::new().create(true).truncate(false).write(true).open(&path)?;
  Flock::lock(file, FlockArg::LockExclusiveNonblock).map_err(|(_, error)| {
    anyhow!("another session-files run or restore holds {}: {error}", path.display())
  })
}

/// Lowers the I/O priority of this thread, and of the processes it starts, to the lowest best-effort level.
fn lower_io_priority() -> Result<()> {
  #[cfg(target_os = "linux")]
  {
    use std::process::Command;

    let thread = nix::unistd::gettid().to_string();
    let status = Command::new("ionice").args(["-c", "2", "-n", "7", "-p", &thread]).status()?;
    if !status.success() {
      bail!("ionice could not lower the priority of the session-files run");
    }
  }
  Ok(())
}

/// What the next run would move, read-only, on a thread of low I/O priority.
pub fn plan_list(cfg: &CharlieBotConfig, now: DateTime<Utc>) -> Result<Plan> {
  let (settings, _) = load_settings(cfg)?;
  std::thread::scope(|scope| {
    let planned = scope.spawn(|| {
      lower_io_priority()?;
      let deadline = Deadline::start(Arc::new(SystemClock), Some(RUN_DEADLINE_SECONDS));
      plan(cfg, &settings, now, &deadline)
    });
    planned.join().expect("the session-files plan does not panic")
  })
}

fn cutoff(now: DateTime<Utc>, days: u64) -> i64 {
  now.timestamp().saturating_sub_unsigned(days.saturating_mul(86_400))
}

pub(super) fn plan(
  cfg: &CharlieBotConfig,
  settings: &SessionFilesSettings,
  now: DateTime<Utc>,
  deadline: &Deadline,
) -> Result<Plan> {
  let home = &cfg.charliebot_home;
  let all = select::session_dirs(&home.join(SESSIONS_DIR_NAME))?;
  let mut plan = select::candidates(&all, cutoff(now, settings.days_after_close), deadline)?;
  let user_home = PathBuf::from(charliebot_core::paths::expanduser("~"));
  keep_referenced(&mut plan, &all, home, &user_home, deadline)?;
  Ok(plan)
}

/// The totals of one run.
#[derive(Default)]
pub(super) struct Totals {
  sessions: usize,
  files: usize,
  bytes: u64,
  expired: usize,
  sessions_left: usize,
  bytes_left: u64,
  kept: BTreeMap<&'static str, u64>,
  problems: Vec<String>,
  records: Vec<String>,
}

impl Totals {
  fn record(&mut self, session: &PlannedSession, files: &[&Movable], result: &str) {
    for file in files {
      let path = session.dir.join(&file.rel);
      let path = charliebot_core::paths::display(&path).replace(['\t', '\r', '\n'], " ");
      self.records.push(format!("{}\t{}\t{path}\t{result}", session.id, file.size));
    }
  }

  fn summary(&self, free: Option<u64>) -> String {
    let kept =
      self.kept.iter().map(|(reason, bytes)| format!("{reason}={bytes}")).collect::<Vec<_>>();
    let free = free.map_or_else(|| "unread".to_string(), |bytes| format!("{} GB", bytes / GB));
    format!(
      "session-files: sessions={} files={} bytes_moved={} copies_ended={} free_at_repository={free} sessions_left={} bytes_left={}\nbytes kept: {}",
      self.sessions,
      self.files,
      self.bytes,
      self.expired,
      self.sessions_left,
      self.bytes_left,
      kept.join(" ")
    )
  }
}

/// One run: the old copies end, then each qualifying session moves until the bound on `clock` passes. The returned text
/// is the run's totals; a run with a problem is an error whose first line names the first cause. A bound that passes
/// after a session moved is no problem: the totals name what is left for the next run.
pub(super) fn run(
  cfg: &CharlieBotConfig,
  now: DateTime<Utc>,
  clock: Arc<dyn Clock>,
) -> Result<String> {
  let (settings, restic) = load_settings(cfg)?;
  // A repository address may carry a credential, so no error names it.
  move_sessions(cfg, now, clock, &settings, restic)
    .map_err(|error| format!("{error:#}").replace(&settings.repository, "[repository]"))
    .map_err(anyhow::Error::msg)
}

fn move_sessions(
  cfg: &CharlieBotConfig,
  now: DateTime<Utc>,
  clock: Arc<dyn Clock>,
  settings: &SessionFilesSettings,
  restic: ResticSettings,
) -> Result<String> {
  let home = &cfg.charliebot_home;
  let _lock = lock(home)?;
  lower_io_priority()?;
  let scratch = scratch_dir(home);
  discard_copy(&scratch)?;
  let repository = Repository::open(restic)?;
  let floor = settings.free_space_floor_gb.saturating_mul(GB);
  let stays = Duration::days(i64::try_from(settings.days_copy_stays)?);
  // The old copies end before the switch sign is taken: a stopped prune loses nothing, and its length has no bound.
  let mut totals = Totals { expired: repository.expire(now - stays)?, ..Totals::default() };
  // A release switch and a disk sweep wait while this is held, from the reference search to the end of the run.
  let _sign = switch_sign::hold(home).context("taking the switch sign")?;
  let deadline = Deadline::start(clock, Some(RUN_DEADLINE_SECONDS));
  let plan = plan(cfg, settings, now, &deadline)?;
  totals
    .problems
    .extend(plan.unread.iter().map(|(id, error)| format!("session {id} was not read: {error}")));
  let mut records = Records { dir: home.join(RECORDS_DIR_NAME), now, file: None };
  let mut free = None;
  for (index, session) in plan.sessions.iter().enumerate() {
    for kept in &session.kept {
      *totals.kept.entry(kept.reason.as_str()).or_default() += kept.size;
    }
    if session.files.is_empty() {
      continue;
    }
    if deadline.expired() {
      if totals.sessions == 0 {
        totals.problems.push(format!("stopped: {}", deadline.stop_reason()));
      } else {
        for left in plan.sessions[index..].iter().filter(|left| !left.files.is_empty()) {
          totals.sessions_left += 1;
          totals.bytes_left += left.files.iter().map(|file| file.size).sum::<u64>();
        }
      }
      break;
    }
    match free_bytes(&settings.repository) {
      Ok(bytes) if bytes >= floor => free = Some(bytes),
      Ok(bytes) => {
        totals.problems.push(format!(
          "stopped: {} GB free at the repository, under the floor of {} GB",
          bytes / GB,
          settings.free_space_floor_gb
        ));
        free = Some(bytes);
        break;
      }
      Err(error) => {
        totals.problems.push(format!("stopped: {error:#}"));
        break;
      }
    }
    let one = Move { repository: &repository, settings, session, scratch: &scratch, now };
    if let Err(error) = one.run(&mut totals) {
      totals.problems.push(format!("session {}: {error:#}", session.id));
    }
    records.append(&mut totals.records)?;
  }
  let summary = totals.summary(free.or_else(|| free_bytes(&settings.repository).ok()));
  if totals.problems.is_empty() {
    return Ok(summary);
  }
  bail!("{}\n{summary}", totals.problems.join("\n"))
}

struct Move<'a> {
  repository: &'a Repository,
  settings: &'a SessionFilesSettings,
  session: &'a PlannedSession,
  scratch: &'a Path,
  now: DateTime<Utc>,
}

impl Move<'_> {
  /// Saves, compares and removes the session's files. One unequal or changed file keeps them all local.
  fn run(&self, totals: &mut Totals) -> Result<()> {
    let session = self.session;
    let paths: Vec<PathBuf> =
      session.files.iter().map(|file| session.dir.join(&file.rel)).collect();
    let snapshot = self.repository.save(&paths, self.scratch, &session.id)?;
    let equal = compare(self.repository, &snapshot, self.scratch, &paths)?;
    let all: Vec<&Movable> = session.files.iter().collect();
    // The session's state is read again, from its whole chat log, directly before the removal.
    if !select::qualifies(&session.dir, cutoff(self.now, self.settings.days_after_close), true)? {
      totals.record(session, &all, "kept:session-changed");
      return Ok(());
    }
    remove_compared(session, &paths, &equal, totals, |files| self.note(files))
  }

  /// Adds this move to the session's note of moved files, before the first removal.
  fn note(&self, files: &[&Movable]) -> Result<()> {
    let path = self.session.dir.join(MOVED_FILE_NAME);
    let bytes: u64 = files.iter().map(|file| file.size).sum();
    let ends = self.now + Duration::days(i64::try_from(self.settings.days_copy_stays)?);
    let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
    let heading = if file.metadata()?.len() == 0 { "# Moved files\n" } else { "" };
    write!(
      file,
      "{heading}\n## {}\n\n{} files, {bytes} bytes moved to an encrypted copy. The copy ends on {}.\nBring them back \
       with `charliebot session-files restore --session {}`.\n",
      self.now.format("%Y-%m-%d"),
      files.len(),
      ends.format("%Y-%m-%d"),
      self.session.id
    )
    .with_context(|| format!("writing {}", path.display()))?;
    file.sync_all().with_context(|| format!("writing {}", path.display()))
  }
}

/// The local paths whose bytes equal the snapshot's, from a fetch that finished.
pub(super) fn compare(
  repository: &Repository,
  snapshot: &str,
  scratch: &Path,
  paths: &[PathBuf],
) -> Result<HashSet<PathBuf>> {
  let wanted: HashSet<&PathBuf> = paths.iter().collect();
  repository.with_copy(snapshot, None, scratch, |copies| {
    let mut equal = HashSet::new();
    for (path, copy) in copies {
      if wanted.contains(path) && same_content(path, &mut open_copy(copy)?)? {
        equal.insert(path.clone());
      }
    }
    Ok(equal)
  })
}

pub(super) fn open_copy(copy: &Path) -> Result<File> {
  File::open(copy).with_context(|| format!("opening the fetched copy {}", copy.display()))
}

/// Removes the session's files, each one only when it compared equal and has not changed since it was listed. One that
/// did not keeps the rest local. `note` records the move before the first removal.
pub(super) fn remove_compared(
  session: &PlannedSession,
  paths: &[PathBuf],
  equal: &HashSet<PathBuf>,
  totals: &mut Totals,
  note: impl FnOnce(&[&Movable]) -> Result<()>,
) -> Result<()> {
  let all: Vec<&Movable> = session.files.iter().collect();
  let bad = session
    .files
    .iter()
    .zip(paths)
    .find(|(file, path)| !equal.contains(*path) || !unchanged(path, file))
    .map(|(_, path)| (path, if equal.contains(path) { "changed" } else { "unequal" }));
  if let Some((path, why)) = bad {
    totals.record(session, &all, &format!("kept:{why}"));
    bail!("{} is {why}, so the session's files stay local", path.display());
  }
  note(&all)?;
  let mut removed = Vec::new();
  let mut failure = None;
  for (file, path) in session.files.iter().zip(paths) {
    if !unchanged(path, file) {
      failure =
        Some(anyhow!("{} changed, so the rest of the session's files stay local", path.display()));
      break;
    }
    if let Err(error) = fs::remove_file(path) {
      failure = Some(anyhow!("removing {}: {error}", path.display()));
      break;
    }
    removed.push(file);
  }
  totals.sessions += usize::from(!removed.is_empty());
  totals.files += removed.len();
  totals.bytes += removed.iter().map(|file| file.size).sum::<u64>();
  totals.record(session, &removed, "moved");
  totals.record(session, &all[removed.len()..], "kept:not-removed");
  remove_empty_dirs(&session.dir, &removed);
  failure.map_or(Ok(()), Err)
}

/// Whether the file at `path` still has the size, mtime and inode it was listed with.
fn unchanged(path: &Path, file: &Movable) -> bool {
  fs::symlink_metadata(path).is_ok_and(|now| {
    now.is_file()
      && now.len() == file.size
      && select::mtime_ns(&now) == file.mtime_ns
      && now.ino() == file.inode
  })
}

/// Whether the local file holds exactly the bytes of `copy`. A file that cannot be opened is not equal.
pub(super) fn same_content(path: &Path, copy: &mut dyn Read) -> Result<bool> {
  let Ok(mut local) = OpenOptions::new().read(true).custom_flags(nix::libc::O_NOFOLLOW).open(path)
  else {
    return Ok(false);
  };
  let mut ours = vec![0; 1 << 16];
  let mut theirs = vec![0; 1 << 16];
  loop {
    let read = read_full(copy, &mut theirs).context("reading the fetched copy")?;
    let Ok(ours_read) = read_full(&mut local, &mut ours) else { return Ok(false) };
    if ours[..ours_read] != theirs[..read] {
      return Ok(false);
    }
    if read == 0 {
      return Ok(true);
    }
  }
}

fn read_full(source: &mut dyn Read, buffer: &mut [u8]) -> io::Result<usize> {
  let mut filled = 0;
  while filled < buffer.len() {
    match source.read(&mut buffer[filled..]) {
      Ok(0) => break,
      Ok(read) => filled += read,
      Err(error) if error.kind() == ErrorKind::Interrupted => {}
      Err(error) => return Err(error),
    }
  }
  Ok(filled)
}

/// Removes the directories the removed files left empty, up to the session directory. `data` stays.
fn remove_empty_dirs(session: &Path, removed: &[&Movable]) {
  let mut dirs: Vec<&Path> = removed
    .iter()
    .flat_map(|file| file.rel.ancestors().skip(1))
    .filter(|dir| !dir.as_os_str().is_empty())
    .collect();
  dirs.sort_by(|left, right| {
    right.components().count().cmp(&left.components().count()).then(left.cmp(right))
  });
  dirs.dedup();
  let data = charliebot_store::layout::data_dir(session);
  for dir in dirs {
    let path = session.join(dir);
    if path != data {
      // A directory that still holds something stays.
      let _ = fs::remove_dir(path);
    }
  }
}

/// The record file of one run, written session by session, so a run that is cut leaves what it moved.
struct Records {
  dir: PathBuf,
  now: DateTime<Utc>,
  file: Option<File>,
}

impl Records {
  /// Writes `lines` out and empties it. The first lines create the file.
  fn append(&mut self, lines: &mut Vec<String>) -> Result<()> {
    if lines.is_empty() {
      return Ok(());
    }
    let path = self.dir.join(format!("{}.tsv", self.now.format("%Y%m%dT%H%M%SZ")));
    let file = match &mut self.file {
      Some(file) => file,
      empty => {
        fs::create_dir_all(&self.dir)
          .with_context(|| format!("creating {}", self.dir.display()))?;
        let file = OpenOptions::new()
          .write(true)
          .create_new(true)
          .open(&path)
          .with_context(|| format!("creating {}", path.display()))?;
        empty.insert(file)
      }
    };
    file
      .write_all((lines.join("\n") + "\n").as_bytes())
      .and_then(|()| file.sync_data())
      .with_context(|| format!("writing {}", path.display()))?;
    lines.clear();
    Ok(())
  }
}
