//! What each category of blocking work read from storage during one server start.
//!
//! [`measured`] charges a piece of work with the calling thread's `/proc/thread-self/io` deltas. Nested work is charged
//! to the inner category alone. A walk that splits across threads carries its caller's category to each worker
//! ([`current`], [`inherit`]). [`report`] logs `startup_blocking_reads` once and ends the recording, so the server's
//! later work runs unmeasured. Reads outside a measured piece of work show as the process total less the categories.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fs;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::proc_identity::read_self_storage_reads;

#[derive(Clone, Copy, Default)]
struct Reads {
  calls: u64,
  bytes: u64,
  syscalls: u64,
}

static RECORDING: AtomicBool = AtomicBool::new(true);
static LEDGER: Mutex<BTreeMap<&'static str, Reads>> = Mutex::new(BTreeMap::new());

thread_local! {
  static CATEGORY: Cell<Option<&'static str>> = const { Cell::new(None) };
  /// What the measured work nested in the open one has been charged with.
  static NESTED: RefCell<(u64, u64)> = const { RefCell::new((0, 0)) };
}

/// The calling thread's storage bytes read and read syscalls.
fn thread_reads() -> Option<(u64, u64)> {
  let text = fs::read_to_string("/proc/thread-self/io").ok()?;
  let field =
    |name: &str| text.lines().find_map(|line| line.strip_prefix(name)?.trim().parse::<u64>().ok());
  Some((field("read_bytes:")?, field("syscr:")?))
}

/// Runs `work` and charges its reads to `category`.
pub fn measured<T>(category: &'static str, work: impl FnOnce() -> T) -> T {
  if !RECORDING.load(Ordering::Relaxed) {
    return work();
  }
  let Some(before) = thread_reads() else { return work() };
  let outer = CATEGORY.replace(Some(category));
  let outer_nested = NESTED.replace((0, 0));
  let result = work();
  CATEGORY.set(outer);
  let nested = NESTED.replace(outer_nested);
  if let Some(after) = thread_reads() {
    let total = (after.0 - before.0, after.1 - before.1);
    NESTED.with_borrow_mut(|sum| {
      sum.0 += total.0;
      sum.1 += total.1;
    });
    let mut ledger = LEDGER.lock().expect("the read ledger is not poisoned");
    let entry = ledger.entry(category).or_default();
    entry.calls += 1;
    entry.bytes += total.0.saturating_sub(nested.0);
    entry.syscalls += total.1.saturating_sub(nested.1);
  }
  result
}

/// The category of the measured work open on this thread.
pub fn current() -> Option<&'static str> {
  CATEGORY.get()
}

/// Runs `work` on another thread under the category its caller read with [`current`].
pub fn inherit<T>(category: Option<&'static str>, work: impl FnOnce() -> T) -> T {
  match category {
    Some(category) => measured(category, work),
    None => work(),
  }
}

/// Logs what each category read since the process started, beside the process's own totals, and ends the recording.
pub fn report() {
  if !RECORDING.swap(false, Ordering::Relaxed) {
    return;
  }
  let ledger = std::mem::take(&mut *LEDGER.lock().expect("the read ledger is not poisoned"));
  let join = |value: fn(&Reads) -> u64| {
    ledger
      .iter()
      .map(|(category, reads)| format!("{category}={}", value(reads)))
      .collect::<Vec<_>>()
      .join(" ")
  };
  let (process_read_bytes, process_read_syscalls) = read_self_storage_reads().unzip();
  tracing::info!(
    calls = %join(|reads| reads.calls),
    read_bytes = %join(|reads| reads.bytes),
    read_syscalls = %join(|reads| reads.syscalls),
    process_read_bytes,
    process_read_syscalls,
    "startup_blocking_reads"
  );
}
