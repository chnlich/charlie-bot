//! `charliebot state copy`: write every file copy the state database still owes.
//!
//! A row whose `*_sig` mark is due owes its `doc` to the file it copies. For each owed copy this pass looks at
//! the file: bytes equal to `doc` settle the mark alone; a file that still matches the kept mark — or that was
//! never written — gets `doc` through an atomic write synced before the mark settles; a file that changed since the
//! mark wins, and its session's rows are taken back from the files with the import's own reader. A missing
//! session directory is never recreated. The command holds the home's writer fence, so it runs only beside no
//! server, and a stop in the middle leaves every unsettled mark owed for the next call.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use anyhow::Result;
use charliebot_core::fsutil;
use charliebot_core::metadata_slot::METADATA_FILE_NAME;
use charliebot_state_db::{FileMark, StateDb};

use crate::Store;
use crate::message_sig::parse_message_sig;
use crate::state_messages::stamp_message_sig;
use crate::state_sync::{Opener, Rows, write_message_diff};

/// The `user_version` at which the database decides and rows owe their file copies.
const OWED_COPIES_VERSION: u32 = 2;

/// What one `state copy` pass did.
#[derive(Debug, Default, PartialEq)]
pub struct StateCopyOutcome {
  /// File copies written from their rows.
  pub copied: usize,
  /// Copies the files won: rows taken back from disk instead of written.
  pub kept_files: usize,
  /// Copies that could not be written; each has one line in `lines`.
  pub failed: usize,
  /// One line per kept file and per failed copy, in the order they happened.
  pub lines: Vec<String>,
}

/// What one owed copy's look at the file decided.
enum CopyStep {
  /// The file already holds the row's bytes: settle the mark to the file's current state.
  Settle(FileMark),
  /// The row's bytes were written into the file: settle the mark to the file's new state.
  Written(FileMark),
  /// The file won: the session's rows come from what the files now state.
  Keep { rows: Box<Rows>, won: FileWon },
}

/// Why the files won an owed copy.
enum FileWon {
  /// The file's content or mark moved since the row was written.
  Changed,
  /// The file is gone while the mark remembers it.
  Missing,
  /// The session's directory is gone — the race-guard case; the pass's own pre-pass covers the rest.
  DirectoryGone,
}

impl Store {
  /// The `user_version` of the home's `state.sqlite3`, `None` when there is none.
  pub fn state_db_version(&self) -> Result<Option<u32>> {
    Ok(charliebot_state_db::user_version(
      &self.cfg.charliebot_home.join(charliebot_state_db::FILE_NAME),
    )?)
  }

  /// Whether the home's state database is at the version whose rows owe their file copies — `state copy`'s
  /// cheap look before it takes the writer fence. A missing database or an older one owes nothing.
  pub fn state_copy_applies(&self) -> Result<bool> {
    Ok(self.state_db_version()?.is_some_and(|version| version >= OWED_COPIES_VERSION))
  }

  /// Whether any row's copy mark is still due — `state copy`'s look before it takes the writer fence, so a home
  /// with nothing owed answers without the fence even beside a running server. The partial indexes serve it.
  pub fn state_copies_owed(&self) -> Result<bool> {
    let path = self.cfg.charliebot_home.join(charliebot_state_db::FILE_NAME);
    Ok(
      !charliebot_state_db::owed_session_docs(&path)?.is_empty()
        || !charliebot_state_db::owed_run_docs(&path)?.is_empty(),
    )
  }

  /// Write every file copy `state.sqlite3` still owes: the `doc` of each session row into its `metadata.json`
  /// and of each run row into its record, settling each mark once its file agrees. The caller holds the home's
  /// writer fence; with no database, or one below the version that owes copies, nothing changes. Chat lines and
  /// message text are not copies this command covers.
  pub fn copy_state_files(&self) -> Result<StateCopyOutcome> {
    if !self.state_copy_applies()? {
      return Ok(StateCopyOutcome::default());
    }
    let path = self.cfg.charliebot_home.join(charliebot_state_db::FILE_NAME);
    // The owed lookups read the partial indexes alone, so a home with nothing owed never pays the write open's
    // quick_check.
    let owed_sessions = charliebot_state_db::owed_session_docs(&path)?;
    let owed_runs = charliebot_state_db::owed_run_docs(&path)?;
    if owed_sessions.is_empty() && owed_runs.is_empty() {
      return Ok(StateCopyOutcome::default());
    }
    // `state copy` preserves the version that owes the copies and never rebuilds: a damaged file fails the
    // command and stays for the server's next start.
    let db = self.state_db_open(Opener::Copy)?;
    let mut out = StateCopyOutcome::default();
    self.keep_gone_sessions(&db, &owed_sessions, &owed_runs, &mut out)?;
    // Session documents first: a kept file takes the whole session's rows from disk, and that read must see the
    // metadata.json copies this pass already wrote.
    for (id, due) in &owed_sessions {
      self.copy_session_doc(db.as_ref(), id, *due, &mut out)?;
    }
    for (session, run, due) in &owed_runs {
      self.copy_run_doc(db.as_ref(), session, run, *due, &mut out)?;
    }
    Ok(out)
  }

  /// Every owed copy of a session whose directory is gone keeps its files — there are none — in one decision:
  /// the session's rows go, one line names it, and each owed copy counts. The directory is never recreated.
  fn keep_gone_sessions(
    &self,
    db: &StateDb,
    owed_sessions: &[(String, FileMark)],
    owed_runs: &[(String, String, FileMark)],
    out: &mut StateCopyOutcome,
  ) -> Result<()> {
    let run_counts: BTreeMap<&str, usize> =
      owed_runs.iter().fold(BTreeMap::new(), |mut counts, (s, _, _)| {
        *counts.entry(s.as_str()).or_default() += 1;
        counts
      });
    let session_ids: BTreeSet<&str> = owed_sessions
      .iter()
      .map(|(id, _)| id.as_str())
      .chain(owed_runs.iter().map(|(s, _, _)| s.as_str()))
      .collect();
    let session_owed: BTreeSet<&str> = owed_sessions.iter().map(|(id, _)| id.as_str()).collect();
    for id in session_ids {
      // A directory that cannot be looked at is not gone: its copies fail one by one and stay owed.
      if !matches!(self.session_dir_gone(id), Ok(true)) {
        continue;
      }
      let copies =
        usize::from(session_owed.contains(id)) + run_counts.get(id).copied().unwrap_or(0);
      let owned = id.to_string();
      db.write(move |tx| tx.delete_session(&owned))?;
      out.kept_files += copies;
      out.lines.push(format!("kept session {id}: its directory is gone"));
    }
    Ok(())
  }

  /// One owed session document copy.
  fn copy_session_doc(
    &self,
    db: &StateDb,
    id: &str,
    due: FileMark,
    out: &mut StateCopyOutcome,
  ) -> Result<()> {
    let Some(row) = db.reader().get_session(id)? else { return Ok(()) };
    if row.meta_sig != Some(due) {
      return Ok(());
    }
    let step = match self.doc_step(&self.metadata_path(id), id, &row.doc, due) {
      Ok(step) => step,
      Err(error) => {
        out.failed += 1;
        out.lines.push(format!("session {id}: {error:#}"));
        return Ok(());
      }
    };
    self.apply_copy_step(db, id, None, due, step, out)
  }

  /// One owed run record copy.
  fn copy_run_doc(
    &self,
    db: &StateDb,
    session_id: &str,
    run_id: &str,
    due: FileMark,
    out: &mut StateCopyOutcome,
  ) -> Result<()> {
    let Some(row) = db.reader().get_run(session_id, run_id)? else { return Ok(()) };
    if row.file_sig != Some(due) {
      return Ok(());
    }
    let path = self.run_metadata_path(session_id, run_id);
    let step = match self.doc_step(&path, session_id, &row.doc, due) {
      Ok(step) => step,
      Err(error) => {
        out.failed += 1;
        out.lines.push(format!("run {session_id}/{run_id}: {error:#}"));
        return Ok(());
      }
    };
    self.apply_copy_step(db, session_id, Some(run_id), due, step, out)
  }

  /// What the file at `path` decides for one owed copy of session `session_id`'s `doc`, kept at mark `due`.
  /// File-level problems are the caller's per-copy failure; a missing session directory is never recreated.
  fn doc_step(&self, path: &Path, session_id: &str, doc: &str, due: FileMark) -> Result<CopyStep> {
    if self.session_dir_gone(session_id)? {
      return Ok(CopyStep::Keep { rows: Box::new(Rows::default()), won: FileWon::DirectoryGone });
    }
    match FileMark::of(path)? {
      Some(now) => {
        if fs::read(path)? == doc.as_bytes() {
          return Ok(CopyStep::Settle(now));
        }
        if now.size == due.size && now.mtime_ns == due.mtime_ns {
          self.write_doc(path, doc)?;
          return Ok(CopyStep::Written(self.written_mark(path)?));
        }
        Ok(CopyStep::Keep {
          rows: Box::new(self.file_rows_now(session_id)?),
          won: FileWon::Changed,
        })
      }
      None => {
        if due.size == 0 && due.mtime_ns == 0 {
          self.write_doc(path, doc)?;
          return Ok(CopyStep::Written(self.written_mark(path)?));
        }
        Ok(CopyStep::Keep {
          rows: Box::new(self.file_rows_now(session_id)?),
          won: FileWon::Missing,
        })
      }
    }
  }

  /// Whether session `id`'s directory is gone. Any other failure to look at it is an error, never "gone".
  fn session_dir_gone(&self, id: &str) -> std::io::Result<bool> {
    match fs::metadata(self.session_dir(id)) {
      Ok(found) => Ok(!found.is_dir()),
      Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
      Err(error) => Err(error),
    }
  }

  /// `doc` into `path` through an atomic write that is synced before it returns: the mark settles durably right
  /// after, and this short-lived process would exit before a background sync ran. The parent directories a run
  /// record needs are created — a session's own directory already stands, a missing one never reaches here.
  fn write_doc(&self, path: &Path, doc: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
      fs::create_dir_all(parent)?;
    }
    fsutil::atomic_write_text_synced(path, doc)?;
    Ok(())
  }

  /// The agreed mark of `path` right after [`Store::write_doc`] put `doc` there.
  fn written_mark(&self, path: &Path) -> Result<FileMark> {
    FileMark::of(path)?
      .ok_or_else(|| anyhow::anyhow!("{} vanished right after its write", path.display()))
  }

  /// The session's rows as its files state them now — the import's own read, message rows included:
  /// the kept files' derivation lands whole.
  fn file_rows_now(&self, id: &str) -> Result<Rows> {
    let marks = self.state_marks(id)?;
    self.file_rows(id, &marks, true)
  }

  /// Land one decided copy step: settle the mark, count the write, or take the session's rows from the files.
  fn apply_copy_step(
    &self,
    db: &StateDb,
    session_id: &str,
    run_id: Option<&str>,
    due: FileMark,
    step: CopyStep,
    out: &mut StateCopyOutcome,
  ) -> Result<()> {
    match step {
      CopyStep::Settle(mark) => self.settle_copy_mark(db, session_id, run_id, due, mark)?,
      CopyStep::Written(mark) => {
        self.settle_copy_mark(db, session_id, run_id, due, mark)?;
        out.copied += 1;
      }
      CopyStep::Keep { rows, won } => {
        self.apply_kept_rows(db, session_id, run_id, *rows, &won)?;
        out.kept_files += 1;
        out.lines.push(kept_line(session_id, run_id, &won));
      }
    }
    Ok(())
  }

  /// Take the session's rows from what its files state, under the import's own read. The copy this keep settles
  /// lands through its own row; a row whose copy is still owed keeps its due mark for its own step, so a file
  /// that never changed is not overwritten by this re-import.
  fn apply_kept_rows(
    &self,
    db: &StateDb,
    session_id: &str,
    run_id: Option<&str>,
    rows: Rows,
    won: &FileWon,
  ) -> Result<()> {
    let wipe = matches!(won, FileWon::DirectoryGone);
    let id = session_id.to_string();
    let kept_run = run_id.map(str::to_string);
    db.write(move |tx| {
      let meta_due =
        tx.get_session(&id)?.and_then(|row| row.meta_sig).is_some_and(|mark| mark.copy_due);
      if wipe || kept_run.is_none() || !meta_due {
        match &rows.session {
          None => tx.delete_session(&id)?,
          Some(session) => tx.upsert_session(session)?,
        }
      }
      for old in tx.session_runs(&id)? {
        let owed = old.file_sig.is_some_and(|mark| mark.copy_due);
        let kept = kept_run.as_deref() == Some(old.id.as_str());
        if !rows.runs.contains_key(&old.id) && (wipe || kept || !owed) {
          tx.delete_run(&id, &old.id)?;
        }
      }
      for (run, row) in &rows.runs {
        let owed =
          tx.get_run(&id, run)?.and_then(|old| old.file_sig).is_some_and(|mark| mark.copy_due);
        let kept = kept_run.as_deref() == Some(run.as_str());
        if wipe || kept || !owed {
          tx.upsert_run(row)?;
        }
      }
      // The message rows have no file copy of their own: the kept files' derivation lands whole.
      let stored_messages = tx.session_messages(&id)?;
      write_message_diff(tx, &id, &stored_messages, &rows.messages)?;
      let position =
        rows.session.as_ref().and_then(|row| row.msg_sig.as_deref()).and_then(parse_message_sig);
      if let Some(sig) = position {
        stamp_message_sig(tx, &id, sig.position)?;
      }
      Ok(())
    })?;
    Ok(())
  }

  /// Settle the owed mark `due` to `mark` in one write; `run_id` picks the run row's `file_sig`, `None` the
  /// session row's `meta_sig`.
  fn settle_copy_mark(
    &self,
    db: &StateDb,
    session_id: &str,
    run_id: Option<&str>,
    due: FileMark,
    mark: FileMark,
  ) -> Result<()> {
    let session_id = session_id.to_string();
    let run_id = run_id.map(str::to_string);
    db.write(move |tx| match &run_id {
      Some(run_id) => tx.settle_run_file(&session_id, run_id, due, mark),
      None => tx.settle_session_meta(&session_id, due, mark),
    })?;
    Ok(())
  }
}

/// The line one kept file prints, naming the copy the files won.
fn kept_line(session_id: &str, run_id: Option<&str>, won: &FileWon) -> String {
  let (label, file, why) = match (run_id, won) {
    (_, FileWon::DirectoryGone) => (format!("session {session_id}"), "", "its directory is gone"),
    (Some(run), FileWon::Changed) => {
      (format!("run {session_id}/{run}"), "its record", "changed since the row was written")
    }
    (None, FileWon::Changed) => {
      (format!("session {session_id}"), METADATA_FILE_NAME, "changed since the row was written")
    }
    (Some(run), FileWon::Missing) => (format!("run {session_id}/{run}"), "its record", "is gone"),
    (None, FileWon::Missing) => (format!("session {session_id}"), METADATA_FILE_NAME, "is gone"),
  };
  if file.is_empty() {
    format!("kept {label}: {why}")
  } else {
    format!("kept {label}: {file} {why}")
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::store::test_support::{TestStoreBuilder, make_test_store};
  use charliebot_state_db::StateReader;
  use std::path::PathBuf;

  const DOC: &str = r#"{"name":"synthetic","profile":"manager"}"#;
  const RUN_DOC: &str = r#"{"id":"r","session_id":"s"}"#;

  fn db_path(home: &Path) -> PathBuf {
    home.join(charliebot_state_db::FILE_NAME)
  }

  /// Write session `id`'s metadata and, when `run` is given, run `run`'s record under `sessions/<id>/runs/`.
  fn seed(store: &Store, id: &str, run: Option<&str>) -> Result<()> {
    let meta = store.metadata_path(id);
    fs::create_dir_all(meta.parent().unwrap())?;
    fs::write(&meta, DOC)?;
    if let Some(run) = run {
      let record = store.run_metadata_path(id, run);
      fs::create_dir_all(record.parent().unwrap())?;
      fs::write(&record, RUN_DOC)?;
    }
    Ok(())
  }

  /// Import the seeded files into the database, the way a server start does.
  fn import(store: &Store) -> Result<()> {
    store.sync_state(|| false)?;
    Ok(())
  }

  /// Raise the database to `user_version` 2 and rewrite a row's document and mark to what a version-2 commit
  /// leaves: the new `doc`, and a due mark keeping the file's current size and time.
  fn owe_meta(store: &Store, id: &str, doc: &str) -> Result<()> {
    owe(store, "session", id, None, "meta_sig", doc)
  }

  /// [`owe_meta`] for run `run`'s record: the `file_sig` mark and `doc` columns of its `run` row.
  fn owe_run(store: &Store, session: &str, run: &str, doc: &str) -> Result<()> {
    owe(store, "run", session, Some(run), "file_sig", doc)
  }

  fn owe(
    store: &Store,
    table: &str,
    id: &str,
    run: Option<&str>,
    sig_column: &str,
    doc: &str,
  ) -> Result<()> {
    let home = store.config().charliebot_home.clone();
    let conn = rusqlite::Connection::open(db_path(&home))?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    conn.pragma_update(None, "user_version", 2)?;
    let file = match table {
      "session" => store.metadata_path(id),
      _ => store.run_metadata_path(id, run.unwrap()),
    };
    let mark = FileMark::of(&file)?.unwrap();
    let due = FileMark::due(mark.size, mark.mtime_ns).to_string();
    let sql = match table {
      "session" => format!("UPDATE session SET {sig_column} = ?1, doc = ?2 WHERE id = ?3"),
      _ => format!("UPDATE run SET {sig_column} = ?1, doc = ?2 WHERE session_id = ?3 AND id = ?4"),
    };
    match (table, run) {
      ("run", Some(run)) => {
        conn.execute(&sql, rusqlite::params![due, doc, id, run])?;
      }
      _ => {
        conn.execute(&sql, rusqlite::params![due, doc, id])?;
      }
    }
    Ok(())
  }

  /// The session row's `meta_sig`, or the run row's `file_sig`.
  fn sig_of(store: &Store, id: &str, run: Option<&str>) -> Result<Option<FileMark>> {
    let reader = StateReader::open(db_path(&store.config().charliebot_home))?;
    Ok(match run {
      Some(run) => reader.get_run(id, run)?.and_then(|row| row.file_sig),
      None => reader.get_session(id)?.and_then(|row| row.meta_sig),
    })
  }

  #[test]
  fn an_unchanged_file_gets_the_rows_doc_and_a_settled_mark() -> Result<()> {
    let (_home, store) = make_test_store();
    seed(&store, "s", None)?;
    import(&store)?;
    owe_meta(&store, "s", r#"{"name":"new","profile":"manager"}"#)?;
    fsutil::clear_synced_write_steps();
    let outcome = store.copy_state_files()?;
    assert_eq!(
      fsutil::synced_write_steps(),
      ["sync", "rename"],
      "the doc is on disk before the mark settles"
    );
    assert_eq!((outcome.copied, outcome.kept_files, outcome.failed), (1, 0, 0));
    assert!(outcome.lines.is_empty());
    assert_eq!(
      fs::read_to_string(store.metadata_path("s"))?,
      r#"{"name":"new","profile":"manager"}"#
    );
    let mark = sig_of(&store, "s", None)?.unwrap();
    assert!(!mark.copy_due);
    assert_eq!(mark, FileMark::of(&store.metadata_path("s"))?.unwrap());
    // The version that owes the copies survives the pass, so a retry after a failure still applies.
    assert_eq!(store.state_db_version()?, Some(2));
    let again = store.copy_state_files()?;
    assert_eq!((again.copied, again.kept_files, again.failed), (0, 0, 0));
    assert!(store.check_state()?);
    Ok(())
  }

  #[test]
  fn a_file_that_already_holds_the_doc_only_settles() -> Result<()> {
    let (_home, store) = make_test_store();
    seed(&store, "s", None)?;
    import(&store)?;
    let doc = r#"{"name":"new","profile":"manager"}"#;
    owe_meta(&store, "s", doc)?;
    // An older release wrote the same bytes: the file's mark moved, its content did not.
    fs::write(store.metadata_path("s"), doc)?;
    let outcome = store.copy_state_files()?;
    assert_eq!((outcome.copied, outcome.kept_files, outcome.failed), (0, 0, 0));
    assert!(!sig_of(&store, "s", None)?.unwrap().copy_due);
    Ok(())
  }

  #[test]
  fn a_file_changed_since_the_mark_wins_and_its_rows_come_back() -> Result<()> {
    let (_home, store) = make_test_store();
    seed(&store, "s", Some("r"))?;
    import(&store)?;
    owe_meta(&store, "s", r#"{"name":"new","profile":"manager"}"#)?;
    owe_run(&store, "s", "r", r#"{"id":"r","session_id":"s","changed":true}"#)?;
    // An older release changed both files after the marks were kept.
    fs::write(store.metadata_path("s"), r#"{"name":"older","profile":"manager"}"#)?;
    fs::write(store.run_metadata_path("s", "r"), r#"{"id":"r","session_id":"s","older":true}"#)?;
    let outcome = store.copy_state_files()?;
    assert_eq!(outcome.copied, 0);
    assert_eq!(outcome.kept_files, 2, "{:?}", outcome.lines);
    assert_eq!(outcome.failed, 0);
    assert_eq!(outcome.lines.len(), 2);
    let reader = StateReader::open(db_path(&store.config().charliebot_home))?;
    assert_eq!(reader.get_session("s")?.unwrap().doc, r#"{"name":"older","profile":"manager"}"#);
    assert_eq!(
      reader.get_run("s", "r")?.unwrap().doc,
      r#"{"id":"r","session_id":"s","older":true}"#
    );
    assert!(!sig_of(&store, "s", None)?.unwrap().copy_due);
    assert!(!sig_of(&store, "s", Some("r"))?.unwrap().copy_due);
    Ok(())
  }

  #[test]
  fn a_kept_session_does_not_regress_a_run_whose_file_never_changed() -> Result<()> {
    let (_home, store) = make_test_store();
    seed(&store, "s", Some("r"))?;
    import(&store)?;
    owe_meta(&store, "s", r#"{"name":"new","profile":"manager"}"#)?;
    owe_run(&store, "s", "r", r#"{"id":"r","session_id":"s","changed":true}"#)?;
    // Only metadata.json moved under an older release; the run record still holds its old bytes.
    fs::write(store.metadata_path("s"), r#"{"name":"older","profile":"manager"}"#)?;
    let outcome = store.copy_state_files()?;
    assert_eq!(outcome.copied, 1, "the unchanged run record still gets the row's doc");
    assert_eq!(outcome.kept_files, 1, "{:?}", outcome.lines);
    assert_eq!(
      fs::read_to_string(store.run_metadata_path("s", "r"))?,
      r#"{"id":"r","session_id":"s","changed":true}"#
    );
    let reader = StateReader::open(db_path(&store.config().charliebot_home))?;
    assert_eq!(reader.get_session("s")?.unwrap().doc, r#"{"name":"older","profile":"manager"}"#);
    assert_eq!(
      reader.get_run("s", "r")?.unwrap().doc,
      r#"{"id":"r","session_id":"s","changed":true}"#
    );
    assert!(!sig_of(&store, "s", Some("r"))?.unwrap().copy_due);
    Ok(())
  }

  #[test]
  fn a_row_whose_file_was_never_written_gets_it() -> Result<()> {
    let (_home, store) = make_test_store();
    // A version-2 commit can owe a copy of a file that does not exist yet: the kept mark is 0:0.
    let meta = store.metadata_path("s");
    fs::create_dir_all(meta.parent().unwrap())?;
    store.sync_state(|| false)?;
    let conn = rusqlite::Connection::open(db_path(&store.config().charliebot_home))?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    conn.pragma_update(None, "user_version", 2)?;
    conn.execute(
      "INSERT INTO session (id, doc, facts, meta_sig, log_sig, runs_sig) \
       VALUES ('s', ?1, '{}', 'due:0:0', NULL, NULL)",
      [DOC],
    )?;
    let outcome = store.copy_state_files()?;
    assert_eq!((outcome.copied, outcome.kept_files, outcome.failed), (1, 0, 0));
    assert_eq!(fs::read_to_string(&meta)?, DOC);
    Ok(())
  }

  #[test]
  fn a_missing_session_directory_is_counted_and_never_recreated() -> Result<()> {
    let (_home, store) = make_test_store();
    seed(&store, "s", Some("r"))?;
    import(&store)?;
    owe_meta(&store, "s", r#"{"name":"new","profile":"manager"}"#)?;
    owe_run(&store, "s", "r", r#"{"id":"r","session_id":"s","new":true}"#)?;
    fs::remove_dir_all(store.session_dir("s"))?;
    let outcome = store.copy_state_files()?;
    assert_eq!(outcome.copied, 0);
    assert_eq!(outcome.kept_files, 2, "{:?}", outcome.lines);
    assert_eq!(outcome.lines.len(), 1, "one line names the gone directory");
    assert!(!store.session_dir("s").exists(), "the directory is not recreated");
    let reader = StateReader::open(db_path(&store.config().charliebot_home))?;
    assert!(reader.get_session("s")?.is_none());
    assert!(reader.session_runs("s")?.is_empty());
    Ok(())
  }

  #[test]
  fn a_session_directory_that_cannot_be_looked_at_is_not_gone() -> Result<()> {
    let (_home, store) = make_test_store();
    seed(&store, "s", None)?;
    import(&store)?;
    owe_meta(&store, "s", r#"{"name":"new","profile":"manager"}"#)?;
    use std::os::unix::fs::PermissionsExt;
    let sessions = store.config().sessions_dir();
    fs::set_permissions(&sessions, fs::Permissions::from_mode(0o600))?;
    let outcome = store.copy_state_files();
    fs::set_permissions(&sessions, fs::Permissions::from_mode(0o755))?;
    let outcome = outcome?;
    assert_eq!((outcome.copied, outcome.kept_files, outcome.failed), (0, 0, 1), "{outcome:?}");
    assert!(sig_of(&store, "s", None)?.unwrap().copy_due);
    Ok(())
  }

  #[test]
  fn session_dir_gone_counts_only_a_missing_path_or_a_non_directory() -> Result<()> {
    let (_home, store) = make_test_store();
    let dir = store.session_dir("s");
    assert!(store.session_dir_gone("s")?);
    fs::create_dir_all(&dir)?;
    assert!(!store.session_dir_gone("s")?);
    fs::remove_dir(&dir)?;
    fs::write(&dir, "x")?;
    assert!(store.session_dir_gone("s")?);
    let target = dir.with_file_name("elsewhere");
    fs::create_dir_all(&target)?;
    fs::remove_file(&dir)?;
    std::os::unix::fs::symlink(&target, &dir)?;
    assert!(!store.session_dir_gone("s")?);
    fs::remove_file(&dir)?;
    std::os::unix::fs::symlink(dir.with_file_name("nowhere"), &dir)?;
    assert!(store.session_dir_gone("s")?);
    Ok(())
  }

  #[test]
  fn an_unwritable_file_fails_its_copy_and_the_rest_still_land() -> Result<()> {
    let (_home, store) = make_test_store();
    seed(&store, "bad", None)?;
    seed(&store, "good", None)?;
    import(&store)?;
    owe_meta(&store, "bad", r#"{"name":"bad-new","profile":"manager"}"#)?;
    owe_meta(&store, "good", r#"{"name":"good-new","profile":"manager"}"#)?;
    use std::os::unix::fs::PermissionsExt;
    let dir = store.session_dir("bad");
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o555))?;
    let outcome = store.copy_state_files()?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755))?;
    assert_eq!(outcome.copied, 1, "the writable copy still landed");
    assert_eq!(outcome.failed, 1);
    assert_eq!(outcome.lines.len(), 1);
    assert!(outcome.lines[0].contains("bad"));
    // The failed copy's mark stays owed; the other's settled.
    assert!(sig_of(&store, "bad", None)?.unwrap().copy_due);
    assert!(!sig_of(&store, "good", None)?.unwrap().copy_due);
    let retry = store.copy_state_files()?;
    assert_eq!((retry.copied, retry.kept_files, retry.failed), (1, 0, 0));
    assert_eq!(
      fs::read_to_string(store.metadata_path("bad"))?,
      r#"{"name":"bad-new","profile":"manager"}"#
    );
    Ok(())
  }

  #[test]
  fn no_database_or_an_older_version_changes_nothing() -> Result<()> {
    let (_home, store) = make_test_store();
    let empty = tempfile::tempdir()?;
    let bare = TestStoreBuilder::new(empty.path()).build()?;
    assert_eq!(bare.copy_state_files()?, StateCopyOutcome::default());
    assert!(!db_path(empty.path()).exists(), "no database was created");
    seed(&store, "s", None)?;
    import(&store)?; // user_version 1
    assert_eq!(store.copy_state_files()?, StateCopyOutcome::default());
    assert_eq!(fs::read_to_string(store.metadata_path("s"))?, DOC);
    Ok(())
  }
}
