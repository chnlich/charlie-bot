//! Which listened places wait for a catch-up, and the cause each catch-up try keeps. A failed place is held: until a
//! try catches it up, only a catch-up try (`catch_up_retry`) moves its read points. A live message still lands, and the
//! missed messages below it stay above the read point for the next try or the next walk. Arrival event ids derive from
//! the message id, so a message read twice is stored once.
//!
//! This module imports nothing of the crate: the read-point writers and `ThreadReplyError::failure` read it, and the
//! walk that fills it reads them.

use std::cell::RefCell;
use std::collections::HashSet;
use std::fmt::Display;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, MutexGuard};

/// A held place: the CharlieBot home, the platform's name and the listener file's key.
pub(super) type PlaceId = (PathBuf, &'static str, String);

static HELD: LazyLock<Mutex<HashSet<PlaceId>>> = LazyLock::new(Mutex::default);

tokio::task_local! {
  // Set while one catch-up try runs: the cause of the failure the try met.
  static TRY_CAUSE: RefCell<Option<String>>;
}

/// Keep `error`, with its source chain, as the cause of the catch-up try that runs on this task. Returns false outside
/// a try, where the caller logs the failure itself.
pub(crate) fn keep_cause(error: &impl Display) -> bool {
  TRY_CAUSE.try_with(|cause| *cause.borrow_mut() = Some(format!("{error:#}"))).is_ok()
}

/// Whether the listener file `key` must keep its read points: its place waits for a catch-up, and the caller is not
/// that catch-up.
pub(crate) fn holds_read_points(home: &Path, platform: &'static str, key: &str) -> bool {
  TRY_CAUSE.try_with(|_| ()).is_err()
    && held().contains(&(home.to_path_buf(), platform, key.to_string()))
}

pub(super) fn held() -> MutexGuard<'static, HashSet<PlaceId>> {
  HELD.lock().expect("the held places are never poisoned")
}

/// Run one catch-up try. A failure returns the cause that `keep_cause` kept, else the error's own text.
pub(super) async fn run_try<E: Display>(
  catch_up: impl Future<Output = Result<usize, E>>,
) -> Result<usize, String> {
  TRY_CAUSE
    .scope(RefCell::new(None), async {
      catch_up.await.map_err(|error| {
        TRY_CAUSE.with(|cause| cause.borrow_mut().take()).unwrap_or_else(|| error.to_string())
      })
    })
    .await
}
