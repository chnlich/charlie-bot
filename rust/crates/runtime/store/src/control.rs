use std::cell::Cell;
use std::panic::Location;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use charliebot_core::logging::STORE_LOG_TARGET;
use charliebot_core::off_worker::off_worker;
use charliebot_core::timefmt::duration_millis;
use crossbeam_utils::atomic::AtomicCell;
use tokio::sync::{Mutex, OwnedMutexGuard};
use tokio::time::Instant;
use uuid::Uuid;

use crate::append_sync::{AppendSyncs, SyncTicket};
use crate::lock_order::{Held, LockOrder, Rank};
use crate::{StoreError, StoreResult};

/// A wait for the lock or a hold of it above this writes one `slow_control_lock` line.
const SLOW_CONTROL_LOCK: Duration = Duration::from_secs(1);

/// Proof that the caller owns this store's tree-wide control lock.
///
/// The guard is intentionally not cloneable. Locked operations accept it by reference and never
/// acquire the lock again, so control-event writes cannot recurse through the lock.
pub struct ControlGuard {
  pub(crate) store_id: Uuid,
  /// A creation may learn its run id only under control. Reserve its lock before entering control.
  pub(crate) registration: OwnedMutexGuard<()>,
  holder: Holder,
  taken_at: &'static Location<'static>,
  wait: Duration,
  locked: Instant,
  syncs: Arc<AppendSyncs>,
  /// [`AppendSyncs::failures`] when the lock was taken: a later count means a line this holder may have read is gone.
  /// A holder in a read set counts from that set's start ([`ControlGuard::failures_before`]).
  failures_at_take: u64,
  /// Set by `release`, which then owns the durability wait in `drop`'s place.
  released: bool,
  /// The entry that lock order checks read.
  held: Option<Held>,
  /// `None` only while `drop` runs.
  guard: Option<OwnedMutexGuard<()>>,
}

tokio::task_local! {
  static LOCK_WAITS: Cell<LockWait>;
}

/// The control-lock waits of one task, which a caller that times its own steps collects ([`LockWaits::scope`]). Every
/// lock that the task's future takes adds its wait, at whatever depth it takes it; a lock that another task takes for
/// it does not.
#[derive(Clone, Default)]
pub struct LockWaits;

/// The waits since the last [`LockWaits::take`].
#[derive(Clone, Copy, Debug, Default)]
pub struct LockWait {
  pub total: Duration,
  /// The position that held the lock when the longest wait began, or `None` when the lock was free then.
  pub holder: Option<&'static Location<'static>>,
  longest: Duration,
}

impl LockWaits {
  /// Run `work` with these counts collecting its control-lock waits.
  pub fn scope<F: Future>(work: F) -> impl Future<Output = F::Output> + use<F> {
    LOCK_WAITS.scope(Cell::default(), work)
  }

  /// The waits counted since the last call.
  pub fn take() -> LockWait {
    LOCK_WAITS.try_with(Cell::take).unwrap_or_default()
  }

  fn add(cell: &Cell<LockWait>, wait: Duration, holder: Option<&'static Location<'static>>) {
    let mut counted = cell.get();
    counted.total += wait;
    if wait >= counted.longest {
      counted.longest = wait;
      counted.holder = holder;
    }
    cell.set(counted);
  }
}

/// The source position that took the lock, or `None` while the lock is free.
type Holder = Arc<AtomicCell<Option<&'static Location<'static>>>>;

impl ControlGuard {
  /// Release the control lock, then wait until every line appended before the release is on disk, or inside
  /// `Store::narrowed` every such line of the logs that the operation touched.
  ///
  /// The wait covers this holder's appends and those of earlier holders, whose facts this holder may have decided on,
  /// and it runs after the lock is free. A success that follows this call rests on durable facts; a failed fsync
  /// reaches the caller as an error. A guard dropped without `release` waits the same way in `drop`, which can only
  /// log a failure.
  pub async fn release(mut self) -> StoreResult<()> {
    self.released = true;
    let (syncs, failures_before) = (Arc::clone(&self.syncs), self.failures_before());
    let barrier = syncs.barrier();
    drop(self);
    off_worker(|| wait_durable(&syncs, failures_before, &barrier))
  }

  /// Fail when a rollback has taken a line that this operation may have read. A holder calls it before a write that
  /// stores a decision for a later operation to act on, which the failing `release` would come too late to stop.
  pub fn check_reads(&self) -> StoreResult<()> {
    wait_durable(&self.syncs, self.failures_before(), &[])
  }

  /// The rollback count that this holder's reads began at.
  fn failures_before(&self) -> u64 {
    crate::read_set::failures_at_start().unwrap_or(self.failures_at_take)
  }
}

fn wait_durable(
  syncs: &AppendSyncs,
  failures_before: u64,
  barrier: &[SyncTicket],
) -> StoreResult<()> {
  let mut failure = None;
  for ticket in barrier {
    if let Err(error) = ticket.wait() {
      failure.get_or_insert(error.to_string());
    }
  }
  if syncs.failures() != failures_before {
    failure.get_or_insert_with(|| "an append sync failed during the operation".to_string());
  }
  failure.map_or(Ok(()), |message| Err(StoreError::new(message)))
}

impl Drop for ControlGuard {
  /// Clears the holder while the mutex is still held, so a clear never removes the next holder's position, then
  /// releases the mutex before it writes the line, so no waiter waits on the log. A guard that did not `release` waits
  /// for durability here, after the lock is free.
  fn drop(&mut self) {
    let hold = self.locked.elapsed();
    let barrier = if self.released { Vec::new() } else { self.syncs.barrier() };
    self.holder.store(None);
    drop(self.held.take());
    drop(self.guard.take());
    if !self.released
      && let Err(error) = off_worker(|| wait_durable(&self.syncs, self.failures_before(), &barrier))
    {
      tracing::error!(
        target: STORE_LOG_TARGET,
        location = format!("{}:{}", self.taken_at.file(), self.taken_at.line()),
        "a control guard dropped without release: {error}"
      );
    }
    if self.wait > SLOW_CONTROL_LOCK || hold > SLOW_CONTROL_LOCK {
      tracing::warn!(
        target: STORE_LOG_TARGET,
        location = format!("{}:{}", self.taken_at.file(), self.taken_at.line()),
        wait_ms = duration_millis(self.wait),
        hold_ms = duration_millis(hold),
        "slow_control_lock"
      );
    }
  }
}

pub(crate) struct ControlLock {
  order: Arc<LockOrder>,
  syncs: Arc<AppendSyncs>,
  store_id: Uuid,
  mutex: Arc<Mutex<()>>,
  holder: Holder,
  /// Held by the one ordinary caller that is queued on `mutex`, so a user's send has at most one of them ahead of it.
  turn: Arc<Mutex<()>>,
  /// The user sends that wait for `mutex`. An ordinary caller that gets the lock while this is above zero gives it up
  /// once, to the sends queued by then.
  users_waiting: Arc<AtomicUsize>,
}

/// One user send's entry in [`ControlLock::users_waiting`], removed on drop so an abandoned wait leaves no count.
struct UserWait(Arc<AtomicUsize>);

impl UserWait {
  fn enter(count: Arc<AtomicUsize>) -> Self {
    count.fetch_add(1, Ordering::SeqCst);
    Self(count)
  }
}

impl Drop for UserWait {
  fn drop(&mut self) {
    self.0.fetch_sub(1, Ordering::SeqCst);
  }
}

impl ControlLock {
  pub(crate) fn new(store_id: Uuid, syncs: Arc<AppendSyncs>) -> Self {
    Self {
      store_id,
      mutex: Arc::new(Mutex::new(())),
      holder: Holder::default(),
      turn: Arc::default(),
      users_waiting: Arc::default(),
      order: Arc::default(),
      syncs,
    }
  }

  /// The record of the locks held, which the control, run and metadata locks share.
  pub(crate) fn order(&self) -> &Arc<LockOrder> {
    &self.order
  }

  #[track_caller]
  pub(crate) fn lock(&self) -> impl Future<Output = ControlGuard> + Send + use<> {
    self.queue(Location::caller(), false)
  }

  /// [`ControlLock::lock`] ahead of every queued ordinary caller: the wait is what is left of one hold, or one hold more
  /// when an ordinary caller has already given the lock up once. For a write a person is waiting on.
  #[track_caller]
  pub(crate) fn lock_for_user(&self) -> impl Future<Output = ControlGuard> + Send + use<> {
    self.queue(Location::caller(), true)
  }

  /// [`ControlLock::lock_for_user`] when `for_user`, else [`ControlLock::lock`].
  #[track_caller]
  pub(crate) fn lock_as(
    &self,
    for_user: bool,
  ) -> impl Future<Output = ControlGuard> + Send + use<> {
    self.queue(Location::caller(), for_user)
  }

  fn queue(
    &self,
    caller: &'static Location<'static>,
    for_user: bool,
  ) -> impl Future<Output = ControlGuard> + Send + use<> {
    let (store_id, mutex, holder) =
      (self.store_id, Arc::clone(&self.mutex), Arc::clone(&self.holder));
    let syncs = Arc::clone(&self.syncs);
    let order = Arc::clone(&self.order);
    let (turn, users_waiting) = (Arc::clone(&self.turn), Arc::clone(&self.users_waiting));
    async move {
      order.check(Rank::Control);
      let registration = Arc::new(Mutex::new(())).try_lock_owned().expect("private mutex");
      let queued = Instant::now();
      let ahead = LOCK_WAITS.try_with(|_| holder.load()).ok();
      let guard = if for_user {
        let _wait = UserWait::enter(users_waiting);
        mutex.lock_owned().await
      } else {
        let _turn = turn.lock().await;
        let guard = Arc::clone(&mutex).lock_owned().await;
        if users_waiting.load(Ordering::SeqCst) == 0 {
          guard
        } else {
          // The mutex is fair: this hands it to the waiting user sends and queues behind them. Once only, so sends that
          // keep arriving do not starve this caller.
          drop(guard);
          mutex.lock_owned().await
        }
      };
      let locked = Instant::now();
      holder.store(Some(caller));
      let wait = locked - queued;
      if let Some(ahead) = ahead {
        LOCK_WAITS.with(|cell| LockWaits::add(cell, wait, ahead));
      }
      ControlGuard {
        registration,
        store_id,
        holder,
        taken_at: caller,
        wait,
        locked,
        failures_at_take: syncs.failures(),
        syncs,
        released: false,
        held: Some(order.hold(Rank::Control)),
        guard: Some(guard),
      }
    }
  }

  /// The source position that holds the lock now, as `<file>:<line>`.
  pub(crate) fn holder(&self) -> Option<String> {
    self.holder.load().map(|caller| format!("{}:{}", caller.file(), caller.line()))
  }

  pub(crate) fn validate(&self, guard: &ControlGuard) -> Result<(), String> {
    if guard.store_id == self.store_id {
      Ok(())
    } else {
      Err("control guard belongs to another store".to_string())
    }
  }
}

#[cfg(test)]
mod tests {
  use std::sync::Mutex as StdMutex;

  use charliebot_core::test_support::{RecordedEvents, install_events};

  use super::*;

  #[tokio::test]
  async fn the_holder_names_the_position_that_took_the_lock_until_the_guard_drops() {
    let control = ControlLock::new(Uuid::nil(), Arc::default());
    assert_eq!(control.holder(), None);
    let (guard, line) = (control.lock().await, line!());
    assert_eq!(control.holder(), Some(format!("{}:{line}", file!())));
    drop(guard);
    assert_eq!(control.holder(), None);
  }

  #[tokio::test]
  async fn a_users_send_takes_the_lock_ahead_of_the_queued_ordinary_callers() {
    let control = ControlLock::new(Uuid::nil(), Arc::default());
    let order = Arc::new(StdMutex::new(Vec::new()));
    let holder = control.lock().await;
    let spawn =
      |name: &'static str, wait: std::pin::Pin<Box<dyn Future<Output = ControlGuard> + Send>>| {
        let order = Arc::clone(&order);
        tokio::spawn(async move {
          let _guard = wait.await;
          order.lock().unwrap().push(name);
        })
      };
    let mut waiters = Vec::new();
    for (name, wait) in [
      ("first", Box::pin(control.lock()) as std::pin::Pin<Box<dyn Future<Output = _> + Send>>),
      ("second", Box::pin(control.lock())),
      ("send", Box::pin(control.lock_for_user())),
    ] {
      waiters.push(spawn(name, wait));
      tokio::task::yield_now().await;
    }
    drop(holder);
    for waiter in waiters {
      waiter.await.unwrap();
    }
    assert_eq!(*order.lock().unwrap(), ["send", "first", "second"]);
  }

  #[tokio::test]
  async fn an_ordinary_caller_gets_its_turn_while_user_sends_keep_arriving() {
    let control = ControlLock::new(Uuid::nil(), Arc::default());
    let order = Arc::new(StdMutex::new(Vec::new()));
    let holder = control.lock().await;
    let write = {
      let (wait, order) = (control.lock(), Arc::clone(&order));
      tokio::spawn(async move {
        let _guard = wait.await;
        order.lock().unwrap().push("write");
      })
    };
    tokio::task::yield_now().await;
    let first_send = tokio::spawn(control.lock_for_user());
    tokio::task::yield_now().await;
    drop(holder);
    let first_send = first_send.await.unwrap();
    // The next send arrives while the first holds the lock, after the write has queued again.
    let second_send = {
      let (wait, order) = (control.lock_for_user(), Arc::clone(&order));
      tokio::spawn(async move {
        let _guard = wait.await;
        order.lock().unwrap().push("second send");
      })
    };
    tokio::task::yield_now().await;
    drop(first_send);
    write.await.unwrap();
    second_send.await.unwrap();
    assert_eq!(*order.lock().unwrap(), ["write", "second send"]);
  }

  #[tokio::test(start_paused = true)]
  async fn a_slow_wait_or_hold_logs_the_callers_position_and_a_fast_one_logs_nothing() {
    let events = RecordedEvents::default();
    let _capture = install_events(Arc::new(events.clone()));
    let control = ControlLock::new(Uuid::nil(), Arc::default());
    let slow_lines = || {
      let mut lines = events.events();
      lines.retain(|line| line.get("message").is_some_and(|name| name == "slow_control_lock"));
      lines
    };

    let guard = control.lock().await;
    tokio::time::advance(SLOW_CONTROL_LOCK).await;
    drop(guard);
    assert_eq!(slow_lines().len(), 0, "a hold at the threshold writes no line");

    let (holder, holder_line) = (control.lock().await, line!());
    let (waiter, waiter_line) = (control.lock(), line!());
    let waiting = tokio::spawn(waiter);
    tokio::task::yield_now().await;
    tokio::time::advance(SLOW_CONTROL_LOCK * 2).await;
    drop(holder);
    drop(waiting.await.unwrap());

    let lines = slow_lines();
    assert_eq!(lines.len(), 2, "one line for the slow hold and one for the slow wait: {lines:?}");
    for (line, position, wait_ms, hold_ms) in
      [(&lines[0], holder_line, "0", "2000"), (&lines[1], waiter_line, "2000", "0")]
    {
      assert!(line["location"].contains(&format!("{}:{position}", file!())), "{line:?}");
      assert_eq!((line["wait_ms"].as_str(), line["hold_ms"].as_str()), (wait_ms, hold_ms));
    }
  }
}
