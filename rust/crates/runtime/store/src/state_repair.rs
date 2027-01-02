//! The repair that brings a session's files back to what the state database committed, while the database decides
//! (`user_version` 2). The server's start and `charliebot state copy` both run it. One session is repaired from its
//! committed rows and its files:
//!
//! - A document whose mark differs from its file is written from its row's `doc`: the row wins.
//! - A run record with no row that holds no bytes, or only zeros, is what a power cut leaves of a record that was
//!   never committed: it goes.
//! - In the log, the bytes after the agreed length (`log_sig`) keep their chat content and the fact lines that an
//!   owed entry holds; any other fact line was never committed and goes, and so does a line that does not parse. An
//!   owed line that the log and its archives lack is appended.
//! - A log shorter than its agreed length, with nothing to explain the loss, was damaged from outside: the operator
//!   is told once and no row is deleted.
//! - Every file is synced, its directory entry included, before the transaction that settles it, so the next repair
//!   finishes one that was cut.
//!
//! The module also holds the other start path, for owed lines that a database at `user_version` 1 still carries.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result};
use charliebot_core::fsutil::{self, StagedFile};
use charliebot_state_db::{FileMark, OWED_ONLY_KIND, OwedRow, SessionRow, StateDb};
use serde_json::Value;

use crate::Store;
use crate::chat_event_type::is_chat_content;
use crate::chat_events::decode_line;
use crate::lock::lock;
use crate::message_sig::{mark_part, message_sig_text, parse_message_sig, run_mark_part};
use crate::state_messages::stamp_message_sig;
use crate::state_sync::{Opener, Rows, sync_directories, write_message_diff};

/// The `user_version` at which the database decides.
pub(crate) const DECIDING_VERSION: u32 = 2;

/// The threads that compare the marks with the files.
const STAT_THREADS: usize = 8;

/// What the repair of one or more sessions did.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Repair {
  /// Documents written from their rows.
  pub(crate) documents: usize,
  /// Owed lines appended to a log.
  pub(crate) restored: usize,
  /// Lines removed from a log.
  pub(crate) removed: usize,
  /// Sessions that could not be repaired; each has one line in `lines`.
  pub(crate) failed: usize,
  /// One line for each damaged log and each failure.
  pub(crate) lines: Vec<String>,
}

impl Repair {
  fn changed(&self) -> bool {
    self.documents + self.restored + self.removed > 0
  }

  fn add(&mut self, other: Repair) {
    self.documents += other.documents;
    self.restored += other.restored;
    self.removed += other.removed;
    self.failed += other.failed;
    self.lines.extend(other.lines);
  }
}

/// One owed entry: the line's byte offset in the log when it was written, and the line.
struct Entry {
  offset: u64,
  line: String,
}

/// The entries of the owed rows, in offset order.
fn owed_entries(rows: &[OwedRow]) -> Result<Vec<Entry>> {
  let mut entries = Vec::new();
  for text in rows.iter().flat_map(|row| row.text.split('\n')) {
    let (offset, line) = text.split_once(' ').context("an owed entry has no offset")?;
    let offset =
      offset.parse().with_context(|| format!("an owed offset is no number: {offset}"))?;
    entries.push(Entry { offset, line: line.to_string() });
  }
  entries.sort_by_key(|entry| entry.offset);
  Ok(entries)
}

/// The log after the repair, and what it took.
struct LogPlan {
  /// The bytes of the old log that stay as they are.
  keep: usize,
  /// The bytes that follow them.
  tail: Vec<u8>,
  removed: usize,
  restored: usize,
}

/// Whether `line` may stay after the agreed length: chat content, or a fact line that an owed entry holds.
fn stays(line: &[u8], owed: &mut HashMap<&[u8], usize>) -> bool {
  let Ok(event) = decode_line(line) else { return false };
  let kind = event.get("type").and_then(Value::as_str).unwrap_or_default();
  if is_chat_content(kind, event.get("content").is_some_and(Value::is_string)) {
    return true;
  }
  match owed.get_mut(line) {
    Some(left) if *left > 0 => {
      *left -= 1;
      true
    }
    _ => false,
  }
}

/// Plan the log's new bytes. The lines that start at or after `agreed` are judged by [`stays`]; `None` says that no
/// commit names a length, so every line stays but a last one that does not parse. `archived` answers the archive
/// files' lines and is asked only when an owed line is not in the live log.
fn plan_log(
  old: &[u8],
  agreed: Option<usize>,
  entries: &[Entry],
  archived: impl FnOnce() -> Result<Vec<Vec<u8>>>,
) -> Result<LogPlan> {
  let mut owed: HashMap<&[u8], usize> = HashMap::new();
  for entry in entries {
    *owed.entry(entry.line.as_bytes()).or_default() += 1;
  }
  // The first line that starts at or after the agreed length, or else the last line.
  let from = match agreed {
    Some(0) => 0,
    Some(agreed) => old
      .get(agreed - 1..)
      .and_then(|rest| rest.iter().position(|byte| *byte == b'\n'))
      .map_or(old.len(), |at| agreed + at),
    None => old
      .strip_suffix(b"\n")
      .unwrap_or(old)
      .iter()
      .rposition(|b| *b == b'\n')
      .map_or(0, |at| at + 1),
  };
  let mut tail = Vec::new();
  let mut removed = 0;
  for segment in old[from..].split_inclusive(|byte| *byte == b'\n') {
    let complete = segment.ends_with(b"\n");
    let line = segment.strip_suffix(b"\n").unwrap_or(segment);
    // A power cut can leave a run of zero bytes, also in front of a whole line.
    let line = &line[line.iter().position(|byte| *byte != 0).unwrap_or(line.len())..];
    let keep = complete
      && match agreed {
        Some(_) => stays(line, &mut owed),
        None => decode_line(line).is_ok(),
      };
    if keep {
      tail.extend_from_slice(line);
      tail.push(b'\n');
    } else {
      removed += 1;
    }
  }

  // How often each owed line stands in the log now.
  let mut held: HashMap<&[u8], usize> = owed.keys().map(|line| (*line, 0)).collect();
  let count = |held: &mut HashMap<&[u8], usize>, line: &[u8]| {
    if let Some(found) = held.get_mut(line) {
      *found += 1;
    }
  };
  for line in old[..from].split(|byte| *byte == b'\n').chain(tail.split(|byte| *byte == b'\n')) {
    count(&mut held, line);
  }
  let mut wanted: HashMap<&[u8], usize> = HashMap::new();
  for entry in entries {
    *wanted.entry(entry.line.as_bytes()).or_default() += 1;
  }
  if wanted.iter().any(|(line, wanted)| held[line] < *wanted) {
    for line in archived()? {
      count(&mut held, &line);
    }
  }
  let mut restored = 0;
  for entry in entries {
    let line = entry.line.as_bytes();
    let found = held.get_mut(line).expect("every owed line has a count");
    if *found > 0 {
      *found -= 1;
      continue;
    }
    let ended = tail.last().or_else(|| old[..from].last()).is_none_or(|byte| *byte == b'\n');
    if !ended {
      tail.push(b'\n');
    }
    tail.extend_from_slice(line);
    tail.push(b'\n');
    restored += 1;
  }
  Ok(LogPlan { keep: from, tail, removed, restored })
}

/// The bytes of the file at `path`, none when it does not exist.
fn read_or_empty(path: &Path) -> Result<Vec<u8>> {
  match fs::read(path) {
    Ok(bytes) => Ok(bytes),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(Vec::new()),
    Err(error) => Err(error).with_context(|| path.display().to_string()),
  }
}

/// Write `plan` into the log at `path`, whose bytes are `old`, and sync it. A log that only grows is appended to; any
/// other change replaces the file.
fn write_log(path: &Path, old: &[u8], plan: &LogPlan) -> Result<()> {
  if let Some(more) = plan.tail.strip_prefix(&old[plan.keep..]) {
    let mut file = fs::OpenOptions::new().append(true).create(true).open(path)?;
    file.write_all(more)?;
    file.sync_all()?;
    return Ok(());
  }
  let mut staged = StagedFile::create(path)?;
  staged.file.write_all(&old[..plan.keep])?;
  staged.file.write_all(&plan.tail)?;
  staged.file.sync_all()?;
  staged.publish()?;
  Ok(())
}

/// The plan for a damaged log: nothing of it is cut, and the owed lines it lacks are appended.
fn append_only_plan(old: &[u8], entries: &[Entry]) -> LogPlan {
  let mut tail = Vec::new();
  let mut restored = 0;
  for entry in entries {
    if old.split(|byte| *byte == b'\n').any(|line| line == entry.line.as_bytes()) {
      continue;
    }
    if tail.last().or_else(|| old.last()).is_some_and(|byte| *byte != b'\n') {
      tail.push(b'\n');
    }
    tail.extend_from_slice(entry.line.as_bytes());
    tail.push(b'\n');
    restored += 1;
  }
  LogPlan { keep: old.len(), tail, removed: 0, restored }
}

/// The owed rows of `rows` without the entries `handled` held: an append since the read keeps its entry.
fn settle_owed(
  tx: &mut charliebot_state_db::Tx<'_>,
  id: &str,
  handled: &[OwedRow],
) -> charliebot_state_db::Result<()> {
  for now in tx.owed_rows(id)? {
    let Some(read) = handled.iter().find(|row| row.id == now.id) else { continue };
    let read: BTreeSet<&str> = read.text.split('\n').collect();
    let left: Vec<&str> = now.text.split('\n').filter(|entry| !read.contains(entry)).collect();
    if left.is_empty() && now.kind == OWED_ONLY_KIND {
      tx.delete_message(id, &now.id)?;
    } else {
      tx.set_owed_text(id, &now.id, &left.join("\n"))?;
    }
  }
  Ok(())
}

/// Give a row's marks the values the files have now, keeping a fitting `msg_sig` fitting.
fn set_session_marks(session: &mut SessionRow, meta: Option<FileMark>, log: Option<FileMark>) {
  if let Some(mut sig) = session.msg_sig.as_deref().and_then(parse_message_sig) {
    sig.marks ^= mark_part("meta:", &session.meta_sig) ^ mark_part("meta:", &meta);
    sig.marks ^= mark_part("log:", &session.log_sig) ^ mark_part("log:", &log);
    session.msg_sig = Some(message_sig_text(&sig.position, sig.marks));
  }
  session.meta_sig = meta;
  session.log_sig = log;
}

/// The sessions to repair, and how many the comparison looked at.
pub(crate) struct Found {
  pub(crate) sessions: BTreeSet<String>,
  pub(crate) looked: usize,
}

impl Store {
  /// The sessions with an owed line, with a mark that differs from its file, or with a directory and no row. A due
  /// mark differs from every file.
  pub(crate) fn find_repairs(&self) -> Result<Found> {
    let database = self.cfg.charliebot_home.join(charliebot_state_db::FILE_NAME);
    let marks = charliebot_state_db::file_marks(&database)?;
    let mut sessions: BTreeSet<String> =
      charliebot_state_db::owed_lines(&database)?.into_iter().map(|(id, _)| id).collect();
    let mut files: Vec<(&str, PathBuf, Option<FileMark>)> = Vec::new();
    for (id, meta, log) in &marks.sessions {
      files.push((id, self.metadata_path(id), *meta));
      files.push((id, self.chat_events_path(id), *log));
    }
    for (session, run, mark) in &marks.runs {
      files.push((session, self.run_metadata_path(session, run), *mark));
    }
    let chunk = files.len().div_ceil(STAT_THREADS).max(1);
    let differing = std::thread::scope(|scope| {
      let threads: Vec<_> = files
        .chunks(chunk)
        .map(|files| {
          scope.spawn(move || -> Vec<&str> {
            files
              .iter()
              // A file that cannot be looked at is repaired, and its failure reported there.
              .filter(|(_, path, mark)| FileMark::of(path).map_or(true, |now| now != *mark))
              .map(|(id, _, _)| *id)
              .collect()
          })
        })
        .collect();
      threads
        .into_iter()
        .flat_map(|thread| thread.join().expect("the stat thread does not panic"))
        .map(str::to_string)
        .collect::<Vec<_>>()
    });
    sessions.extend(differing);
    let rows: BTreeSet<&str> = marks.sessions.iter().map(|(id, _, _)| id.as_str()).collect();
    let mut looked = rows.len();
    let directory = self.cfg.sessions_dir();
    let entries = match fs::read_dir(&directory) {
      Ok(entries) => Some(entries),
      Err(error) if error.kind() == ErrorKind::NotFound => None,
      Err(error) => return Err(error).with_context(|| directory.display().to_string()),
    };
    for entry in entries.into_iter().flatten() {
      let Ok(id) = entry?.file_name().into_string() else { continue };
      if !rows.contains(id.as_str())
        && !crate::task_tree::is_staging_name(&id)
        && self.metadata_path(&id).is_file()
      {
        looked += 1;
        sessions.insert(id);
      }
    }
    Ok(Found { sessions, looked })
  }

  /// Repair each session of `sessions`. A session that cannot be repaired is counted and named, and the rest are
  /// still repaired; a database that fails ends the pass.
  pub(crate) fn repair_sessions(
    &self,
    db: &StateDb,
    sessions: &BTreeSet<String>,
  ) -> Result<(Repair, usize)> {
    let mut total = Repair::default();
    let mut repaired = 0;
    for id in sessions {
      match self.repair_session(db, id) {
        Ok(repair) => {
          repaired += usize::from(repair.changed());
          total.add(repair);
        }
        Err(error) if crate::state_sync::state_db_damage(&error) => return Err(error),
        Err(error) => {
          tracing::error!(session = %id, error = format!("{error:#}"), "state_repair_failed");
          total.failed += 1;
          total.lines.push(format!("session {id}: {error:#}"));
        }
      }
    }
    Ok((total, repaired))
  }

  /// Bring the files of session `id` to its committed rows, then its rows to the files. No other writer of the
  /// session's files may run: at a start no request is served yet, and a running server's caller holds the control
  /// lock. The repair takes the session's event cache lock itself, and drops the store's caches of a session whose
  /// files it changed.
  pub(crate) fn repair_session(&self, db: &StateDb, id: &str) -> Result<Repair> {
    let mut out = Repair::default();
    let (session, runs, _) = db.reader().session_snapshot(id, false)?;
    let owed = {
      let id = id.to_string();
      db.write(move |tx| tx.owed_rows(&id))?
    };
    let sessions_dir = self.cfg.sessions_dir();
    let mut run_marks: BTreeMap<String, Option<FileMark>> = BTreeMap::new();
    let mut meta_mark = None;
    if let Some(row) = &session {
      meta_mark =
        self.repair_document(&self.metadata_path(id), &row.doc, row.meta_sig, &mut out)?;
    }
    for run in &runs {
      let path = self.run_metadata_path(id, &run.id);
      let mark = self.repair_document(&path, &run.doc, run.file_sig, &mut out)?;
      run_marks.insert(run.id.clone(), mark);
    }

    let path = self.chat_events_path(id);
    // A row made for an owed document alone has neither: no commit has named a length of its log.
    let derived = session.as_ref().filter(|row| row.msg_sig.is_some() || row.log_sig.is_some());
    let agreed = derived.map(|row| row.log_sig.map_or(0, |mark| mark.size as usize));
    let entries = owed_entries(&owed)?;
    self.append_syncs.settle(&path);
    let mut damaged = false;
    let rewrote;
    let log_mark = {
      let cache_entry = self.events_cache_entry(id);
      let _cache = lock(&cache_entry, "session event cache mutex");
      let old = read_or_empty(&path)?;
      let missing = agreed.unwrap_or(0).saturating_sub(old.len());
      let mut plan = plan_log(&old, agreed, &entries, || self.archived_lines(id))?;
      if missing > 0 {
        let explained =
          plan.tail.len() + self.archived_since(id, derived.and_then(|row| row.log_sig))?;
        damaged = explained < missing;
      }
      if damaged {
        plan = append_only_plan(&old, &entries);
      }
      out.removed += plan.removed;
      out.restored += plan.restored;
      rewrote = plan.tail[..] != old[plan.keep..];
      if path.exists() || !plan.tail.is_empty() {
        let parent = path.parent().context("a log path has a parent")?;
        fs::create_dir_all(parent)?;
        write_log(&path, &old, &plan)?;
        sync_directories(&path, &sessions_dir)?;
        self.repair_step()?;
        if rewrote {
          self.append_syncs.note_rewritten(&path, fs::metadata(&path)?.len());
        }
      }
      FileMark::of(&path)?
    };
    if damaged {
      let report = format!(
        "The chat log of the session at {} is shorter than what the state database agreed on, and no archive or \
         owed line explains the loss. No row was deleted.",
        self.session_dir(id).display()
      );
      tracing::warn!(session = %id, "state_repair_damaged_log");
      self.state_live.rebuilds.report(report.clone());
      out.lines.push(report);
    }

    if rewrote || out.changed() {
      self.clear_chat_events_cache(id);
      self.invalidate_metadata_cache_entry(id);
      self.node_facts_cache.lock_off_worker("node facts cache").remove(id);
      self.invalidate_tree_index_for("state_repair");
    }

    // The rows are read from the files again, since a derived column can lag its line. A damaged session keeps its
    // rows as they are.
    let rows = if damaged {
      None
    } else {
      let mut marks = self.state_marks(id)?;
      if marks.meta.is_none() {
        None
      } else {
        let mut emptied = Vec::new();
        for run in marks.runs.keys().filter(|run| !run_marks.contains_key(*run)) {
          let path = self.run_metadata_path(id, run);
          if fs::read(&path)?.iter().all(|byte| *byte == 0) {
            fs::remove_file(&path)?;
            emptied.push(run.clone());
          } else {
            fsutil::sync_data(&path)?;
          }
          sync_directories(&path, &sessions_dir)?;
        }
        for run in emptied {
          marks.runs.remove(&run);
        }
        if session.is_none() {
          fsutil::sync_data(&self.metadata_path(id))?;
          sync_directories(&self.metadata_path(id), &sessions_dir)?;
        }
        Some(self.file_rows(id, &marks, true)?)
      }
    };
    self.repair_step()?;
    let id = id.to_string();
    db.write(move |tx| {
      settle_owed(tx, &id, &owed)?;
      match rows {
        Some(rows) => write_rows(tx, &id, rows, log_mark),
        None => {
          for (run, mark) in &run_marks {
            let Some(mut row) = tx.get_run(&id, run)? else { continue };
            if row.file_sig == *mark {
              continue;
            }
            if let Some(mut session) = tx.get_session(&id)?
              && let Some(mut sig) = session.msg_sig.as_deref().and_then(parse_message_sig)
            {
              sig.marks ^= run_mark_part(run, &row.file_sig) ^ run_mark_part(run, mark);
              session.msg_sig = Some(message_sig_text(&sig.position, sig.marks));
              tx.upsert_session(&session)?;
            }
            row.file_sig = *mark;
            tx.upsert_run(&row)?;
          }
          if let Some(mut session) = tx.get_session(&id)? {
            let meta = meta_mark.or(session.meta_sig);
            set_session_marks(&mut session, meta, log_mark);
            tx.upsert_session(&session)?;
          }
          Ok(())
        }
      }
    })?;
    self.repair_step()?;
    Ok(out)
  }

  /// While the database decides, bring the metadata file of session `id` to its committed row, for a start's step that
  /// runs before the session's repair and writes the file again.
  pub(crate) fn restore_committed_metadata(&self, id: &str) -> Result<()> {
    if !self.owed.enabled() || self.state_db_version()? != Some(DECIDING_VERSION) {
      return Ok(());
    }
    let (session, _, _) =
      self.state_db_open(Opener::Comparison)?.reader().session_snapshot(id, false)?;
    if let Some(row) = session {
      let path = self.metadata_path(id);
      self.repair_document(&path, &row.doc, row.meta_sig, &mut Repair::default())?;
      self.invalidate_metadata_cache_entry(id);
    }
    Ok(())
  }

  /// Write `doc` into `path` when the file differs from `stored`, and answer the file's mark. A file that already
  /// holds `doc` is only synced.
  fn repair_document(
    &self,
    path: &Path,
    doc: &str,
    stored: Option<FileMark>,
    out: &mut Repair,
  ) -> Result<Option<FileMark>> {
    let now = FileMark::of(path)?;
    if now.is_some() && now == stored {
      return Ok(now);
    }
    let parent = path.parent().context("a document path has a parent")?;
    fs::create_dir_all(parent)?;
    if fs::read(path).is_ok_and(|bytes| bytes == doc.as_bytes()) {
      fsutil::sync_data(path)?;
    } else {
      fsutil::atomic_write_text_synced(path, doc)
        .with_context(|| format!("writing {}", path.display()))?;
      out.documents += 1;
    }
    sync_directories(path, &self.cfg.sessions_dir())?;
    self.repair_step()?;
    Ok(FileMark::of(path)?)
  }

  /// The lines of session `id`'s archive files.
  fn archived_lines(&self, id: &str) -> Result<Vec<Vec<u8>>> {
    let mut lines = Vec::new();
    for path in self.archive_paths(id)?.iter() {
      let bytes = read_or_empty(path)?;
      lines.extend(bytes.split(|byte| *byte == b'\n').map(<[u8]>::to_vec));
    }
    Ok(lines)
  }

  /// The bytes of the archive files that were written since the log had `agreed`: what a recycle whose step never
  /// reached the database can have moved out of the log.
  fn archived_since(&self, id: &str, agreed: Option<FileMark>) -> Result<usize> {
    let Some(agreed) = agreed else { return Ok(0) };
    let mut bytes = 0;
    for path in self.archive_paths(id)?.iter() {
      if let Some(mark) = FileMark::of(path)?
        && mark.mtime_ns >= agreed.mtime_ns
      {
        bytes += mark.size as usize;
      }
    }
    Ok(bytes)
  }

  /// A test cuts the repair after one of its writes.
  fn repair_step(&self) -> Result<()> {
    #[cfg(any(test, feature = "write-faults"))]
    if self.write_faults.cut_repair() {
      anyhow::bail!("the repair was cut by a test");
    }
    Ok(())
  }

  /// Make a start's files agree with the database, before anything else reads them. While the database decides, each
  /// session that differs is repaired. Otherwise files decide, and only an owed line that an earlier run left in the
  /// database needs work before the import.
  pub fn repair_state_at_start(&self) -> Result<()> {
    if !self.owed.enabled() {
      // Files decide, so a database that cannot be read here stops nothing: the comparison reports it.
      if let Err(error) = self.return_owed_lines() {
        tracing::warn!(error = format!("{error:#}"), "state_owed_lines_unread");
      }
      return Ok(());
    }
    if self.state_db_version()? != Some(DECIDING_VERSION) {
      return self.return_owed_lines();
    }
    let start = Instant::now();
    let found = self.find_repairs()?;
    let (mut total, mut repaired) = (Repair::default(), 0);
    if !found.sessions.is_empty() {
      let db = self.state_db_open(Opener::Comparison)?;
      (total, repaired) = self.repair_sessions(&db, &found.sessions)?;
    }
    if total.failed > 0 {
      self.state_live.rebuilds.report(format!(
        "{} sessions could not be repaired from the state database: {}",
        total.failed,
        total.lines.join("; ")
      ));
    }
    tracing::info!(
      sessions = found.looked,
      examined = found.sessions.len(),
      repaired,
      documents = total.documents,
      lines_restored = total.restored,
      lines_removed = total.removed,
      failed = total.failed,
      elapsed_ms = start.elapsed().as_millis() as u64,
      "state_repair_complete"
    );
    Ok(())
  }

  /// The database holds owed lines while files decide: an older release served in between, and its import may have
  /// run. A line whose id the whole log lacks is appended; every other one is reported and dropped.
  fn return_owed_lines(&self) -> Result<()> {
    let database = self.cfg.charliebot_home.join(charliebot_state_db::FILE_NAME);
    let mut sessions: BTreeMap<String, Vec<OwedRow>> = BTreeMap::new();
    for (session, row) in charliebot_state_db::owed_lines(&database)? {
      sessions.entry(session).or_default().push(row);
    }
    if sessions.is_empty() {
      return Ok(());
    }
    let db: Arc<StateDb> = self.state_db_open(Opener::Comparison)?;
    let sessions_dir = self.cfg.sessions_dir();
    let mut dropped = Vec::new();
    for (id, owed) in sessions {
      let path = self.chat_events_path(&id);
      let old = read_or_empty(&path)?;
      let mut ids = BTreeSet::new();
      let archived = self.archived_lines(&id)?;
      for line in old.split(|byte| *byte == b'\n').chain(archived.iter().map(Vec::as_slice)) {
        ids.extend(decode_line(line).ok().map(|event| line_id(&event)));
      }
      let mut more = Vec::new();
      let there = self.metadata_path(&id).is_file();
      let (mut appended, mut left) = (0, 0);
      for entry in owed_entries(&owed)? {
        let event = decode_line(entry.line.as_bytes()).context("an owed line does not parse")?;
        if there && !ids.contains(&line_id(&event)) {
          more.extend_from_slice(entry.line.as_bytes());
          more.push(b'\n');
          appended += 1;
        } else {
          left += 1;
        }
      }
      if appended > 0 {
        if old.last().is_some_and(|byte| *byte != b'\n') {
          more.insert(0, b'\n');
        }
        fs::create_dir_all(path.parent().context("a log path has a parent")?)?;
        write_log(&path, &old, &LogPlan { keep: old.len(), tail: more, removed: 0, restored: 0 })?;
        sync_directories(&path, &sessions_dir)?;
        tracing::info!(session = %id, lines = appended, "state_owed_lines_returned");
      } else if path.exists() {
        // The lines that are there are on disk before their entries go.
        fsutil::sync_data(&path)?;
        sync_directories(&path, &sessions_dir)?;
      }
      if left > 0 {
        dropped.push(format!("{left} of {}", self.session_dir(&id).display()));
      }
      db.write(move |tx| settle_owed(tx, &id, &owed))?;
    }
    if !dropped.is_empty() {
      self.state_live.rebuilds.report(format!(
        "The state database held lines that were not written back into their chat logs, and dropped them: {}.",
        dropped.join(", ")
      ));
    }
    Ok(())
  }
}

/// The id of one log event, as its owed entry keys it.
fn line_id(event: &Value) -> String {
  let id = &event["id"];
  id.as_str().map_or_else(|| id.to_string(), str::to_string)
}

/// Replace the rows of session `id` with what its files state; `log` is the synced log's mark. No row is deleted but
/// a message row that the files no longer state.
fn write_rows(
  tx: &mut charliebot_state_db::Tx<'_>,
  id: &str,
  rows: Rows,
  log: Option<FileMark>,
) -> charliebot_state_db::Result<()> {
  let Some(mut session) = rows.session else { return Ok(()) };
  let runs: Vec<_> = rows.runs.values().cloned().collect();
  session.log_sig = log;
  if let Some(mut sig) = session.msg_sig.as_deref().and_then(parse_message_sig) {
    sig.marks = crate::message_sig::marks_hash(&session, &runs);
    session.msg_sig = Some(message_sig_text(&sig.position, sig.marks));
  }
  tx.upsert_session(&session)?;
  for run in &runs {
    tx.upsert_run(run)?;
  }
  let stored = tx.session_messages(id)?;
  write_message_diff(tx, id, &stored, &rows.messages)?;
  if let Some(sig) = session.msg_sig.as_deref().and_then(parse_message_sig) {
    stamp_message_sig(tx, id, sig.position)?;
  }
  Ok(())
}
