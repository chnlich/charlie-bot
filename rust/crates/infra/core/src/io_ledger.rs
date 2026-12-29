//! What each category of blocking work reads from storage.
//!
//! [`measured`] charges a piece of work with the calling thread's `/proc/thread-self/io` deltas when the work ends.
//! Nested work is charged to the inner category alone. A walk that splits across threads carries its caller's category
//! to each worker ([`current`], [`inherit`]). [`totals`] copies what has been charged since the process started, and
//! [`Totals::log`] writes one line of what was read since an earlier copy: each category, the server's own bytes
//! without those of its ended children, and the own bytes that no category was charged with. The server logs
//! `startup_blocking_reads` at its first served session list and `read_accounting` every five minutes.
//!
//! The line's field names are read back by name, so renaming one breaks the readback.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fs;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::proc_identity::read_self_own_storage_bytes;

/// One category's running totals. Charges are atomic adds, so no charge site waits on another.
struct Slot {
  category: OnceLock<&'static str>,
  calls: AtomicU64,
  bytes: AtomicU64,
  syscalls: AtomicU64,
}

/// More than the categories the code names; a category past the last slot panics at its first charge.
const SLOTS: usize = 32;

static LEDGER: [Slot; SLOTS] = [const {
  Slot {
    category: OnceLock::new(),
    calls: AtomicU64::new(0),
    bytes: AtomicU64::new(0),
    syscalls: AtomicU64::new(0),
  }
}; SLOTS];

thread_local! {
  static CATEGORY: Cell<Option<&'static str>> = const { Cell::new(None) };
  /// What the measured work nested in the open one has been charged with.
  static NESTED: RefCell<(u64, u64)> = const { RefCell::new((0, 0)) };
}

/// The calling thread's storage bytes read and read syscalls.
pub fn thread_reads() -> Option<(u64, u64)> {
  let text = fs::read_to_string("/proc/thread-self/io").ok()?;
  let field =
    |name: &str| text.lines().find_map(|line| line.strip_prefix(name)?.trim().parse::<u64>().ok());
  Some((field("read_bytes:")?, field("syscr:")?))
}

/// Runs `work` and charges its reads to `category`.
pub fn measured<T>(category: &'static str, work: impl FnOnce() -> T) -> T {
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
    let slot = LEDGER
      .iter()
      .find(|slot| *slot.category.get_or_init(|| category) == category)
      .expect("the read ledger has a slot for each category");
    slot.calls.fetch_add(1, Ordering::Relaxed);
    slot.bytes.fetch_add(total.0.saturating_sub(nested.0), Ordering::Relaxed);
    slot.syscalls.fetch_add(total.1.saturating_sub(nested.1), Ordering::Relaxed);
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

/// One category's charges.
#[derive(Clone, Copy, Default)]
struct Reads {
  calls: u64,
  bytes: u64,
  syscalls: u64,
}

/// A copy of the running totals. The default is the process start.
#[derive(Clone, Default)]
pub struct Totals {
  categories: BTreeMap<&'static str, Reads>,
  own_bytes: Option<u64>,
}

/// What has been charged, and what the server itself has read, since the process started.
pub fn totals() -> Totals {
  let categories = LEDGER
    .iter()
    .filter_map(|slot| {
      let reads = Reads {
        calls: slot.calls.load(Ordering::Relaxed),
        bytes: slot.bytes.load(Ordering::Relaxed),
        syscalls: slot.syscalls.load(Ordering::Relaxed),
      };
      Some((*slot.category.get()?, reads))
    })
    .collect();
  Totals { categories, own_bytes: read_self_own_storage_bytes() }
}

impl Totals {
  /// Logs, under `event`, what was read between `earlier` and this copy. Work that was still open at `earlier` is
  /// charged here in full, so `other_read_bytes` stops at zero when the categories exceed the own bytes.
  pub fn log(&self, event: &'static str, earlier: &Totals) {
    let since: Vec<(&str, Reads)> = self
      .categories
      .iter()
      .filter_map(|(category, now)| {
        let then = earlier.categories.get(category).copied().unwrap_or_default();
        let reads = Reads {
          calls: now.calls - then.calls,
          bytes: now.bytes - then.bytes,
          syscalls: now.syscalls - then.syscalls,
        };
        // A snapshot can split one charge across intervals between the atomic adds.
        (reads.calls > 0 || reads.bytes > 0 || reads.syscalls > 0).then_some((*category, reads))
      })
      .collect();
    let join = |value: fn(&Reads) -> u64| {
      since
        .iter()
        .map(|(category, reads)| format!("{category}={}", value(reads)))
        .collect::<Vec<_>>()
        .join(" ")
    };
    // The process start has read nothing.
    let own_read_bytes =
      self.own_bytes.map(|now| now.saturating_sub(earlier.own_bytes.unwrap_or(0)));
    let charged: u64 = since.iter().map(|(_, reads)| reads.bytes).sum();
    tracing::info!(
      calls = %join(|reads| reads.calls),
      read_bytes = %join(|reads| reads.bytes),
      read_syscalls = %join(|reads| reads.syscalls),
      own_read_bytes,
      other_read_bytes = own_read_bytes.map(|own| own.saturating_sub(charged)),
      "{}",
      event
    );
  }
}
