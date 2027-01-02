//! What an answer waits for: with the database deciding, the commits of the queued jobs, and the fsync only for chat
//! content.

use std::fs;
use std::sync::Arc;
use std::sync::mpsc::{Sender, channel};
use std::thread::JoinHandle;
use std::time::Duration;

use nix::errno::Errno;
use serde_json::json;
use tokio::task::JoinHandle as Task;

use super::{SESSION, deciding, seeded, user};
use crate::state_messages::work;
use crate::store::test_support::make_test_store;
use crate::write_faults::{
  enable_database_authority, hold_append_syncs, inject_append_sync_fault, refuse_state_jobs,
};
use crate::{Store, StoreResult};

/// Long enough for an answer that waits for nothing to arrive.
const SOON: Duration = Duration::from_millis(5);

#[derive(Clone, Copy, Debug)]
enum Operation {
  Send,
  Close,
  Append,
  /// A retry that finds its line in memory and writes nothing.
  ReadOnly,
}

async fn run(store: Arc<Store>, operation: Operation, id: &'static str) -> StoreResult<()> {
  if let Operation::Append = operation {
    return store.append_chat_event(SESSION, user(id)).await.map(drop);
  }
  let guard = store.control_lock().await;
  match operation {
    Operation::Send => drop(store.append_input(&guard, SESSION, user(id)).await?),
    Operation::Close => {
      let event = json!({"id": id, "type": "task_closed", "actor": "system"});
      store.append_control_fact(&guard, SESSION, event).await?;
    }
    Operation::ReadOnly => drop(store.load_chat_events_sync(SESSION)?),
    Operation::Append => unreachable!(),
  }
  guard.release().await
}

fn start(store: &Arc<Store>, operation: Operation, id: &'static str) -> Task<StoreResult<()>> {
  tokio::spawn(run(Arc::clone(store), operation, id))
}

/// Keeps the database writer inside one job until it drops.
struct WriterHold(Option<Sender<()>>, Option<JoinHandle<()>>);

impl Drop for WriterHold {
  fn drop(&mut self) {
    self.0.take();
    self.1.take().unwrap().join().unwrap();
  }
}

fn hold_writer(store: &Store) -> WriterHold {
  let db = store.state_db().unwrap();
  let (entered_tx, entered) = channel();
  let (resume, resumed) = channel::<()>();
  let thread = std::thread::spawn(move || {
    db.write(move |_| {
      entered_tx.send(()).unwrap();
      let _ = resumed.recv();
      Ok(())
    })
    .unwrap();
  });
  entered.recv().unwrap();
  WriterHold(Some(resume), Some(thread))
}

/// Wait until `jobs` counted jobs have been queued since the store opened.
async fn queued(store: &Store, jobs: u64) {
  while store.append_syncs.commits.queued() < jobs {
    tokio::task::yield_now().await;
  }
}

/// The owed entries of a store that opens a copy of the database as it stands.
fn owed_in_a_copy(store: &Store) -> Vec<String> {
  let (home, copy) = make_test_store();
  enable_database_authority(&copy);
  let database = store.state_db().unwrap().path().to_path_buf();
  for suffix in ["", "-wal"] {
    let name = format!("state.sqlite3{suffix}");
    fs::copy(database.with_file_name(&name), home.path().join(&name)).unwrap();
  }
  copy.owed_rows_for_test(SESSION).into_iter().map(|row| row.text).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn with_the_log_sync_held_an_answer_rests_on_its_commit() {
  for (operation, id) in
    [(Operation::Send, "sent"), (Operation::Close, "closed"), (Operation::Append, "appended")]
  {
    let (_home, store) = deciding(0, 0);
    let store = Arc::new(store);
    let hold = hold_append_syncs(&store, &store.chat_events_path(SESSION));
    run(Arc::clone(&store), operation, id).await.unwrap();
    let owed = owed_in_a_copy(&store);
    assert!(owed.iter().any(|entry| entry.contains(id)), "{operation:?}: {owed:?}");
    drop(hold);
  }
}

#[tokio::test(flavor = "multi_thread")]
async fn with_the_writer_held_no_answer_arrives_and_the_control_lock_stays_free() {
  let (_home, store) = deciding(0, 0);
  let store = Arc::new(store);
  let held = hold_writer(&store);
  let mut waiting = vec![start(&store, Operation::Send, "sent")];
  queued(&store, 1).await;
  waiting.push(start(&store, Operation::Close, "closed"));
  waiting.push(start(&store, Operation::Append, "appended"));
  queued(&store, 3).await;
  waiting.push(start(&store, Operation::ReadOnly, ""));
  tokio::time::sleep(SOON).await;
  assert_eq!(waiting.iter().map(Task::is_finished).collect::<Vec<_>>(), [false; 4]);
  // One more holder's release frees the lock and then waits like the others, so the next holder gets it.
  let holder = tokio::spawn(store.control_lock_for_user().await.release());
  let next = store.control_lock_for_user().await;
  assert!(!holder.is_finished());
  drop(held);
  drop(next);
  holder.await.unwrap().unwrap();
  for answer in waiting {
    answer.await.unwrap().unwrap();
  }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_job_fails_the_answers_that_cover_it_and_no_later_one() {
  let (_home, store) = deciding(0, 0);
  let store = Arc::new(store);
  let held = hold_writer(&store);
  refuse_state_jobs(&store, 1);
  let writer = start(&store, Operation::Send, "refused");
  queued(&store, 1).await;
  let reader = start(&store, Operation::ReadOnly, "");
  // The reader has no line of its own to show that its wait began.
  tokio::time::sleep(SOON).await;
  drop(held);
  writer.await.unwrap().unwrap_err();
  reader.await.unwrap().unwrap_err();
  run(Arc::clone(&store), Operation::ReadOnly, "").await.unwrap();
  run(Arc::clone(&store), Operation::Send, "later").await.unwrap();
  // A job that cannot be queued is refused too.
  store.state_db().unwrap().close().unwrap();
  run(Arc::clone(&store), Operation::Append, "unqueued").await.unwrap_err();
}

#[tokio::test(flavor = "multi_thread")]
async fn chat_content_still_waits_for_its_fsync() {
  for fails in [false, true] {
    let (_home, store) = deciding(0, 0);
    let store = Arc::new(store);
    let path = store.chat_events_path(SESSION);
    let hold = hold_append_syncs(&store, &path);
    let _fault = inject_append_sync_fault(&store, &path, usize::from(fails), Errno::EIO as i32);
    let text = json!({"type": "assistant", "content": "made up"});
    let writer = Arc::clone(&store);
    let answer = tokio::spawn(async move { writer.append_chat_event(SESSION, text).await });
    while !hold.reached() {
      tokio::task::yield_now().await;
    }
    tokio::time::sleep(SOON).await;
    assert!(!answer.is_finished());
    drop(hold);
    assert_eq!(answer.await.unwrap().is_err(), fails);
  }
}

#[tokio::test(flavor = "multi_thread")]
async fn callers_share_commits_and_an_answer_with_nothing_queued_makes_none() {
  let (_home, store) = deciding(0, 0);
  let store = Arc::new(store);
  let db = store.state_db().unwrap();
  let held = hold_writer(&store);
  let before = db.commits();
  let callers: Vec<_> = (0..20).map(|_| start(&store, Operation::Append, "shared")).collect();
  queued(&store, 20).await;
  drop(held);
  for caller in callers {
    caller.await.unwrap().unwrap();
  }
  // The held job commits once, and the twenty behind it share the next commit.
  assert_eq!(db.commits() - before, 2);
  run(Arc::clone(&store), Operation::ReadOnly, "").await.unwrap();
  db.write(|_| Ok(())).unwrap();
  assert_eq!(db.commits() - before, 3, "only the barrier committed");
}

/// While the files decide, a send, a close and a release that wrote nothing cost what they did before answers could
/// wait for commits: the log's fsyncs, the jobs' stored rows and the writer's commits.
#[tokio::test(flavor = "multi_thread")]
async fn with_the_switch_off_an_operation_costs_the_same() {
  let (_home, store) = seeded(0, 0);
  let store = Arc::new(store);
  let db = store.state_db().unwrap();
  let path = store.chat_events_path(SESSION);
  let mut cost = Vec::new();
  for (operation, id) in
    [(Operation::Send, "sent"), (Operation::Close, "closed"), (Operation::ReadOnly, "")]
  {
    let fsyncs = inject_append_sync_fault(&store, &path, 0, 0);
    let _ = db.write(|_| Ok(work::take())).unwrap();
    let before = db.commits();
    run(Arc::clone(&store), operation, id).await.unwrap();
    let jobs_commit = !matches!(operation, Operation::ReadOnly);
    while jobs_commit && db.commits() == before {
      std::thread::yield_now();
    }
    let work = db.write(|_| Ok(work::take())).unwrap();
    cost.push((fsyncs.hits().len(), work.rows_read, work.rows_written, db.commits() - before));
  }
  // Per operation: fsyncs of the log, rows its jobs read and wrote, and commits (the job's and the barrier's).
  assert_eq!(cost, [(1, 1, 2, 2), (1, 1, 0, 2), (0, 0, 0, 1)]);
}
