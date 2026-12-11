//! The clock of the chat threads' windows and follow delays: the wall clock in production, and in a test the time the
//! test injects on its own thread.

#[cfg(test)]
use std::cell::Cell;

use charliebot_store::metadata::UtcDateTime;
#[cfg(test)]
use time::OffsetDateTime;

#[cfg(test)]
thread_local! {
  // Each test runs on its own thread, so one test's injected time never reaches another.
  static INJECTED_NOW_MILLIS: Cell<Option<i64>> = const { Cell::new(None) };
}

/// The current time, the clock of the backfill window, the read points and the follow delay.
pub fn now() -> UtcDateTime {
  #[cfg(test)]
  {
    if let Some(millis) = INJECTED_NOW_MILLIS.with(Cell::get) {
      let instant = OffsetDateTime::from_unix_timestamp_nanos(i128::from(millis) * 1_000_000)
        .expect("an injected test time is a valid instant");
      return UtcDateTime::from(instant);
    }
  }
  UtcDateTime::now()
}

/// The current time in milliseconds, the unit the backfill window and the read points share.
pub fn now_millis() -> i64 {
  (now().into_inner().unix_timestamp_nanos() / 1_000_000) as i64
}

/// Reads `now` as the window clock on this thread until the returned guard drops.
#[cfg(test)]
pub(crate) fn inject_now_millis(now: i64) -> InjectedNow {
  INJECTED_NOW_MILLIS.with(|clock| clock.set(Some(now)));
  InjectedNow
}

/// Restores the wall clock on this thread when it drops.
#[cfg(test)]
pub(crate) struct InjectedNow;

#[cfg(test)]
impl Drop for InjectedNow {
  fn drop(&mut self) {
    INJECTED_NOW_MILLIS.with(|clock| clock.set(None));
  }
}
