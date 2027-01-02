//! The single writer: one thread owns the write connection, callers hand it jobs through a queue, and a job's
//! answer goes out only after the commit that holds it has reached the disk.
//!
//! The writer takes the first waiting job, then joins every job that is already queued, at most
//! [`MAX_BATCH`](crate::schema::MAX_BATCH), in the order they came, and runs them under one `BEGIN IMMEDIATE` /
//! `COMMIT`. Each job gets its own savepoint, so a job that fails is undone alone while the rest of its group
//! commits. With `synchronous=FULL` a returned `COMMIT` means the group is durable.
//!
//! A group that cannot begin or commit fails every job in it; a job's own failure fails only that job. A caller
//! that does not wait for its answer hands the job in with [`crate::StateDb::submit`], and its failure goes to the
//! function given at the open. A stopped writer answers every caller it still owes with
//! [`Error::WriterStopped`](crate::Error::WriterStopped), so no caller waits for ever.

use std::any::Any;
use std::collections::{BTreeMap, BTreeSet};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::thread::{Builder, JoinHandle};
use std::time::{Duration, Instant};

use rusqlite::Connection;

use crate::error::{Error, Result};
use crate::mark::FileMark;
use crate::rows::{self, MessageRow, RunRow, SessionRow};
use crate::schema::{self, MAX_BATCH};

/// A job's answer, its value boxed for the type erasure the queue needs.
pub(crate) type Outcome = std::result::Result<Box<dyn Any + Send>, Error>;

/// The caller's work, run inside the writer's transaction.
pub(crate) type Work = Box<dyn FnOnce(&mut Tx<'_>) -> Outcome + Send>;

/// What the queue hands the writer thread.
pub(crate) struct Job {
  /// The caller's work.
  pub(crate) work: Work,
  /// How the finished job answers.
  pub(crate) reply: Reply,
}

/// How a finished job answers its caller.
pub(crate) enum Reply {
  /// A [`crate::StateDb::write`] caller waits on this channel for the value, sent after the commit.
  Wait(Sender<Outcome>),
  /// A [`crate::StateDb::submit`] caller waits for nothing. The caller's own function hears whether the job's work
  /// committed; a failure then goes to the function given at the open.
  Detached(Box<dyn FnOnce(bool) + Send>),
}

/// The state every writer-side piece shares: the detached-failure function and the commit count.
pub(crate) struct Shared {
  /// The function a detached job's failure is reported to, given at the open.
  pub(crate) on_detached_error: Option<Arc<dyn Fn(Error) + Send + Sync>>,
  /// The commits the writer made, for tests and metrics.
  pub(crate) commits: AtomicU64,
}

/// The transaction a write job runs in: the writer's connection inside the job's savepoint of the group's commit.
/// Its methods run this crate's statements and nothing else, so callers never see SQL.
pub struct Tx<'a> {
  pub(crate) conn: &'a Connection,
}

impl Tx<'_> {
  /// Publish version one only when every expected session's stored rows still hold the content the file walk
  /// verified. `expected` maps a session id to [`crate::rows_digest`] of the rows the walk found for it, and
  /// `live_written` names the sessions a live writer committed since the walk began: a difference there is the
  /// live writer's newer snapshot, not a loss. The answer is the ids whose rows match neither, empty when every
  /// session verifies; only then does `user_version` rise to 1.
  pub fn finish_import(
    &self,
    expected: &BTreeMap<String, u128>,
    live_written: &BTreeSet<String>,
  ) -> Result<Vec<String>> {
    let mut lost = Vec::new();
    for (id, digest) in expected {
      let session = self.get_session(id)?;
      let runs = self.session_runs(id)?;
      let messages = self.session_messages(id)?;
      if crate::digest::rows_digest(session.as_ref(), &runs, &messages) != *digest
        && !live_written.contains(id)
      {
        lost.push(id.clone());
      }
    }
    if !lost.is_empty() {
      return Ok(lost);
    }
    self.set_user_version(1)?;
    Ok(lost)
  }

  pub fn delete_run(&self, session_id: &str, id: &str) -> Result<()> {
    self.conn.execute("DELETE FROM run WHERE session_id=? AND id=?", [session_id, id])?;
    Ok(())
  }

  pub fn delete_session(&self, id: &str) -> Result<()> {
    self.conn.execute("DELETE FROM message WHERE session_id=?", [id])?;
    self.conn.execute("DELETE FROM run WHERE session_id=?", [id])?;
    self.conn.execute("DELETE FROM session WHERE id=?", [id])?;
    Ok(())
  }
  /// Insert or replace the session row `row` in this transaction.
  pub fn upsert_session(&self, row: &SessionRow) -> Result<()> {
    rows::upsert_session(self.conn, row)
  }

  /// Insert or replace the run row `row` in this transaction.
  pub fn upsert_run(&self, row: &RunRow) -> Result<()> {
    rows::upsert_run(self.conn, row)
  }

  /// Settle the session row `id`'s `meta_sig` copy mark to `mark` when the column still holds `expected` —
  /// `state copy`'s mark update after it wrote the row's `doc` into `metadata.json`, guarded so a mark that moved
  /// since the copy's scan keeps its own. Answers whether the settle landed.
  pub fn settle_session_meta(&self, id: &str, expected: FileMark, mark: FileMark) -> Result<bool> {
    rows::settle_session_meta(self.conn, id, expected, mark)
  }

  /// Settle the run row `run_id` of session `session_id`'s `file_sig` copy mark to `mark` when the column still
  /// holds `expected`, under [`Tx::settle_session_meta`]'s rule.
  pub fn settle_run_file(
    &self,
    session_id: &str,
    run_id: &str,
    expected: FileMark,
    mark: FileMark,
  ) -> Result<bool> {
    rows::settle_run_file(self.conn, session_id, run_id, expected, mark)
  }

  /// The session row `id`, or `None`.
  pub fn get_session(&self, id: &str) -> Result<Option<SessionRow>> {
    rows::get_session(self.conn, id)
  }

  /// The children of the session `task_parent_id`.
  pub fn session_children(&self, task_parent_id: &str) -> Result<Vec<SessionRow>> {
    rows::session_children(self.conn, task_parent_id)
  }

  /// The run row `run_id` of session `session_id`, or `None`.
  pub fn get_run(&self, session_id: &str, run_id: &str) -> Result<Option<RunRow>> {
    rows::get_run(self.conn, session_id, run_id)
  }

  /// The runs of session `session_id`.
  pub fn session_runs(&self, session_id: &str) -> Result<Vec<RunRow>> {
    rows::session_runs(self.conn, session_id)
  }

  /// The runs of session `session_id` that have not ended.
  pub fn session_unended_runs(&self, session_id: &str) -> Result<Vec<RunRow>> {
    rows::session_unended_runs(self.conn, session_id)
  }

  /// Insert or replace the message row `row` in this transaction.
  pub fn upsert_message(&self, row: &MessageRow) -> Result<()> {
    rows::upsert_message(self.conn, row)
  }

  /// Remove the message row `id` of session `session_id`; the caller's derived set no longer holds it.
  pub fn delete_message(&self, session_id: &str, id: &str) -> Result<()> {
    rows::delete_message(self.conn, session_id, id)
  }

  /// The message row `id` of session `session_id`, or `None`; served by the primary key.
  pub fn get_message(&self, session_id: &str, id: &str) -> Result<Option<MessageRow>> {
    rows::get_message(self.conn, session_id, id)
  }

  /// The message rows of session `session_id` in commit order.
  pub fn session_messages(&self, session_id: &str) -> Result<Vec<MessageRow>> {
    rows::session_messages(self.conn, session_id)
  }

  /// The database's `PRAGMA user_version` as this connection sees it.
  pub fn user_version(&self) -> Result<u32> {
    user_version(self.conn)
  }

  /// Raise `user_version` to `version`. The number only rises through this call: a lower value is refused, and a
  /// value above [`USER_VERSION`](crate::USER_VERSION) is one this build does not know. Setting the current value
  /// is a no-op.
  pub fn set_user_version(&self, version: u32) -> Result<()> {
    set_user_version(self.conn, version)
  }
}

/// The `PRAGMA user_version` of `conn`.
pub(crate) fn user_version(conn: &Connection) -> Result<u32> {
  let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
  u32::try_from(version)
    .map_err(|_| Error::failure(format!("user_version {version} does not fit an unsigned version")))
}

/// Raise `conn`'s `user_version` to `version`, under the rules [`Tx::set_user_version`] states.
pub(crate) fn set_user_version(conn: &Connection, version: u32) -> Result<()> {
  if version > schema::USER_VERSION {
    return Err(Error::failure(format!(
      "user_version {version} is above the highest this crate knows ({})",
      schema::USER_VERSION
    )));
  }
  let current = user_version(conn)?;
  if version < current {
    return Err(Error::failure(format!(
      "user_version only rises through this call; it is already {current}"
    )));
  }
  if version > current {
    conn.pragma_update(None, "user_version", version)?;
  }
  Ok(())
}

/// Start the writer thread on `conn`, answering jobs from `rx` and reporting detached failures through `shared`.
pub(crate) fn spawn(
  conn: Connection,
  rx: Receiver<Job>,
  shared: Arc<Shared>,
) -> std::io::Result<JoinHandle<()>> {
  Builder::new().name("state-db-writer".to_string()).spawn(move || {
    // A panic in the loop would strand every caller; catch it, report it once, and let the channel close so
    // each waiting caller answers WriterStopped.
    if catch_unwind(AssertUnwindSafe(|| writer_loop(&rx, &conn, &shared))).is_err() {
      report(&shared, Error::WriterStopped);
    }
  })
}

/// Report `error` to the function given at the open, when there is one.
pub(crate) fn report(shared: &Shared, error: Error) {
  if let Some(hook) = &shared.on_detached_error {
    hook(error);
  }
}

fn writer_loop(rx: &Receiver<Job>, conn: &Connection, shared: &Arc<Shared>) {
  loop {
    // The first job blocks until one is queued or every sender is gone: the close drains what was handed in and
    // then ends the thread.
    let first = match rx.recv() {
      Ok(job) => job,
      Err(_) => return,
    };
    let mut batch = Vec::with_capacity(MAX_BATCH);
    batch.push(first);
    while batch.len() < MAX_BATCH {
      match rx.try_recv() {
        Ok(job) => batch.push(job),
        Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
      }
    }
    run_group(conn, shared, batch);
  }
}

/// One finished job's answer, paired with how it is delivered.
struct Answer {
  reply: Reply,
  result: Outcome,
}

/// Run `batch` under one commit and answer every job. The answers go out only after the commit is decided, so a
/// caller's value always means its work is durable.
fn run_group(conn: &Connection, shared: &Arc<Shared>, batch: Vec<Job>) {
  let started = Instant::now();
  let jobs = batch.len();
  let mut answers: Vec<Answer> = Vec::with_capacity(batch.len());
  let mut group_error = conn.execute_batch("BEGIN IMMEDIATE").err();
  let begun = group_error.is_none();

  for job in batch {
    if let Some(error) = &group_error {
      answers.push(Answer { reply: job.reply, result: Err(group_failure(error)) });
      continue;
    }
    match run_job(conn, job) {
      Ok(answer) => answers.push(answer),
      // The savepoint machinery failed: this job and every one after it fail with the group.
      Err((reply, error)) => {
        answers.push(Answer { reply, result: Err(group_failure(&error)) });
        group_error = Some(error);
      }
    }
  }

  let mut committed = false;
  if begun && group_error.is_none() {
    match conn.execute_batch("COMMIT") {
      Ok(()) => {
        committed = true;
        shared.commits.fetch_add(1, Ordering::Relaxed);
      }
      Err(error) => group_error = Some(error),
    }
  }
  // Without a commit no job's work is durable, whether the group failed at the commit or part-way through: every
  // answered-Ok becomes an error.
  if let Some(error) = &group_error {
    for answer in &mut answers {
      if answer.result.is_ok() {
        answer.result = Err(group_failure(error));
      }
    }
  }
  if begun && !committed {
    // The transaction is still open; close it before the next group. Best-effort: a failure here surfaces on the
    // next group's BEGIN.
    let _ = conn.execute_batch("ROLLBACK");
  }

  for answer in answers {
    match answer.reply {
      Reply::Wait(sender) => {
        let _ = sender.send(answer.result);
      }
      Reply::Detached(decided) => {
        decided(answer.result.is_ok());
        if let Err(error) = answer.result {
          report(shared, error);
        }
      }
    }
  }
  // The same line form the chat-log sync's slow flush leaves, so the two counts compare.
  let elapsed = started.elapsed();
  if elapsed >= Duration::from_secs(1) {
    tracing::warn!(
      target: charliebot_core::logging::STORE_LOG_TARGET,
      elapsed_ms = elapsed.as_millis(),
      jobs,
      "slow_state_commit"
    );
  }
}

/// Run one job under its own savepoint. `Ok` carries the job's answer — its value or its own failure, already
/// undone alone. `Err` carries the job's reply and the savepoint error, meaning the whole group must abort.
fn run_job(conn: &Connection, job: Job) -> std::result::Result<Answer, (Reply, rusqlite::Error)> {
  let Job { work, reply } = job;
  if let Err(error) = conn.execute_batch("SAVEPOINT cb_job") {
    return Err((reply, error));
  }
  let outcome = catch_unwind(AssertUnwindSafe(|| {
    let mut tx = Tx { conn };
    work(&mut tx)
  }));
  let result = match outcome {
    Ok(result) => result,
    Err(payload) => Err(panic_error(&payload)),
  };
  match result {
    Ok(value) => {
      if let Err(error) = conn.execute_batch("RELEASE SAVEPOINT cb_job") {
        return Err((reply, error));
      }
      Ok(Answer { reply, result: Ok(value) })
    }
    Err(error) => {
      // Undo this job alone and keep the group: the savepoint rollback covers whatever the job wrote.
      if let Err(sqlite_error) = conn
        .execute_batch("ROLLBACK TO SAVEPOINT cb_job")
        .and_then(|()| conn.execute_batch("RELEASE SAVEPOINT cb_job"))
      {
        return Err((reply, sqlite_error));
      }
      Ok(Answer { reply, result: Err(error) })
    }
  }
}

/// The group-level failure every unanswered job of an aborted group gets.
fn group_failure(error: &rusqlite::Error) -> Error {
  if Error::storage(error) {
    return Error::Storage(error.to_string());
  }
  if Error::damage(error) {
    return Error::unusable(format!("the write group's commit failed: {error}"));
  }
  Error::failure(format!("the write group's commit failed: {error}"))
}

/// The error a panicking job reports.
fn panic_error(payload: &(dyn Any + Send)) -> Error {
  let message = payload
    .downcast_ref::<&str>()
    .copied()
    .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
    .unwrap_or("no message");
  Error::failure(format!("a write job panicked: {message}"))
}

#[cfg(test)]
mod tests {
  use std::sync::mpsc::channel;

  use super::*;

  /// A failure that ends the whole transaction part-way through a group, as a full disk does, must not leave an
  /// earlier job of that group answered with its value.
  #[test]
  fn a_group_that_dies_part_way_answers_no_job_with_a_value() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(&schema::schema_sql()).unwrap();
    let shared = Arc::new(Shared { on_detached_error: None, commits: AtomicU64::new(0) });
    let (first_tx, first_rx) = channel();
    let (second_tx, second_rx) = channel();
    let first = Job {
      work: Box::new(|tx| {
        tx.upsert_session(&SessionRow::new("s1", "{}", "{}"))?;
        Ok(Box::new(()))
      }),
      reply: Reply::Wait(first_tx),
    };
    let second = Job {
      work: Box::new(|tx| {
        tx.conn.execute_batch("ROLLBACK")?;
        Ok(Box::new(()))
      }),
      reply: Reply::Wait(second_tx),
    };
    // A detached job behind the failure never runs, and its caller still hears that.
    let (undone_tx, undone_rx) = channel();
    let third = Job {
      work: Box::new(|_| Ok(Box::new(()))),
      reply: Reply::Detached(Box::new(move |committed| undone_tx.send(committed).unwrap())),
    };
    run_group(&conn, &shared, vec![first, second, third]);
    assert!(first_rx.recv().unwrap().is_err());
    assert!(second_rx.recv().unwrap().is_err());
    assert!(!undone_rx.try_recv().unwrap());
    assert!(rows::get_session(&conn, "s1").unwrap().is_none());
  }
}
