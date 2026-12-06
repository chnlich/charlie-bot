//! The memory accounting log: one `memory_accounting` event at server ready and then every five minutes.
//!
//! Each event reads, at that moment, the entry counts of the server's large per-session holders, the process totals
//! that mimalloc reports, and the process's VmRSS and VmHWM from `/proc/self/status`. The readings show which holder
//! follows the resident memory growth. A reading changes no entry, bound or eviction.
//!
//! The parsed-log cache keeps no byte count, so the event carries its event count only. Its bytes are estimated from
//! that count at the 2.3 to 2.8 kB per event measured on 2026-12-04.
//!
//! The event's field names are read back by name, so renaming one breaks the readback.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use charliebot_store::Store;
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;

/// The switch. Unset, `1` and `true` leave the log on; `0` and `false` (any case) turn it off. Any other value stops the
/// server at startup.
pub const ENABLE_MEMORY_ACCOUNTING_LOG: &str = "ENABLE_MEMORY_ACCOUNTING_LOG";

/// The gap between two readings. The first reading is taken when the server is ready.
const READING_INTERVAL: Duration = Duration::from_secs(300);

/// Reads the switch from the environment. An unparseable value is an error that stops startup.
pub fn enabled_from_env() -> Result<bool, String> {
  enabled_from_value(std::env::var(ENABLE_MEMORY_ACCOUNTING_LOG))
}

fn enabled_from_value(value: Result<String, std::env::VarError>) -> Result<bool, String> {
  let value = match value {
    Ok(value) => value,
    Err(std::env::VarError::NotPresent) => return Ok(true),
    Err(std::env::VarError::NotUnicode(raw)) => {
      return Err(format!("{ENABLE_MEMORY_ACCOUNTING_LOG} is not UTF-8: {raw:?}"));
    }
  };
  let trimmed = value.trim();
  if trimmed == "0" || trimmed.eq_ignore_ascii_case("false") {
    Ok(false)
  } else if trimmed == "1" || trimmed.eq_ignore_ascii_case("true") {
    Ok(true)
  } else {
    Err(format!("{ENABLE_MEMORY_ACCOUNTING_LOG} must be 0, false, 1 or true, got {value:?}"))
  }
}

/// Starts the reading loop when `enabled`, and returns `None` when it is off. The loop's first tick is immediate, so its
/// first reading is taken as the server starts to serve.
pub fn start(store: Arc<Store>, enabled: bool) -> Option<JoinHandle<()>> {
  enabled.then(|| tokio::spawn(read_on_interval(store)))
}

async fn read_on_interval(store: Arc<Store>) {
  let mut ticker = tokio::time::interval(READING_INTERVAL);
  ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
  loop {
    ticker.tick().await;
    let store = Arc::clone(&store);
    // The holder counts take store locks, so the reading runs on the blocking pool, not a runtime worker.
    if let Err(error) = tokio::task::spawn_blocking(move || log_reading(&store)).await {
      tracing::error!(error = %error, "memory_accounting_reading_failed");
    }
  }
}

/// Logs one reading. When `/proc/self/status` cannot be read, the error is logged and no event is.
fn log_reading(store: &Store) {
  let status = match read_status() {
    Ok(status) => status,
    Err(error) => {
      tracing::error!(error = %error, "memory_accounting_status_unreadable");
      return;
    }
  };
  let holders = store.holder_counts();
  let allocator = allocator_totals();
  tracing::info!(
    events_cache_sessions = holders.events_cache_sessions,
    events_cache_events = holders.events_cache_events,
    metadata_cache_entries = holders.metadata_cache_entries,
    task_state_tail_cache_entries = holders.task_state_tail_cache_entries,
    activity_cache_entries = holders.activity_cache_entries,
    run_facts_by_session_entries = holders.run_facts_by_session_entries,
    aggregators_entries = holders.aggregators_entries,
    node_facts_cache_entries = holders.node_facts_cache_entries,
    mi_current_commit_bytes = allocator.map(|totals| totals.current_commit),
    mi_peak_commit_bytes = allocator.map(|totals| totals.peak_commit),
    mi_current_rss_bytes = allocator.map(|totals| totals.current_rss),
    mi_peak_rss_bytes = allocator.map(|totals| totals.peak_rss),
    vm_rss_kb = status.vm_rss_kb,
    vm_hwm_kb = status.vm_hwm_kb,
    "memory_accounting"
  );
}

/// The process's resident size and its peak, in kB as `/proc/self/status` writes them.
struct ProcessStatus {
  vm_rss_kb: u64,
  vm_hwm_kb: u64,
}

fn read_status() -> io::Result<ProcessStatus> {
  let text = charliebot_core::proc_identity::read_status_text(std::process::id())?;
  Ok(ProcessStatus { vm_rss_kb: status_kb(&text, "VmRSS:")?, vm_hwm_kb: status_kb(&text, "VmHWM:")? })
}

/// The kB figure on the `/proc/self/status` line that starts with `key`, such as `VmRSS:    14918264 kB`.
fn status_kb(text: &str, key: &str) -> io::Result<u64> {
  text
    .lines()
    .find_map(|line| line.strip_prefix(key))
    .and_then(|rest| rest.trim().strip_suffix(" kB"))
    .and_then(|kb| kb.parse().ok())
    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, format!("{key} with a kB figure is missing")))
}

/// The process totals that mimalloc reports, in bytes.
#[derive(Clone, Copy)]
struct AllocatorTotals {
  current_commit: usize,
  peak_commit: usize,
  current_rss: usize,
  peak_rss: usize,
}

/// mimalloc's process totals. A build that links glibc malloc has none, so its event omits the `mi_` fields.
#[cfg(feature = "use-mimalloc")]
fn allocator_totals() -> Option<AllocatorTotals> {
  let (mut elapsed_msecs, mut user_msecs, mut system_msecs, mut page_faults) = (0, 0, 0, 0);
  let (mut current_rss, mut peak_rss, mut current_commit, mut peak_commit) = (0, 0, 0, 0);
  // SAFETY: mi_process_info writes each of its eight out-parameters, and each one is a live local that outlives the
  // call. It takes no other pointer and allocates nothing on the Rust side.
  unsafe {
    libmimalloc_sys::mi_process_info(
      &mut elapsed_msecs,
      &mut user_msecs,
      &mut system_msecs,
      &mut current_rss,
      &mut peak_rss,
      &mut current_commit,
      &mut peak_commit,
      &mut page_faults,
    )
  };
  Some(AllocatorTotals { current_commit, peak_commit, current_rss, peak_rss })
}

#[cfg(not(feature = "use-mimalloc"))]
fn allocator_totals() -> Option<AllocatorTotals> {
  None
}

#[cfg(test)]
mod tests {
  use std::env::VarError;
  use std::path::Path;

  use charliebot_core::test_support::{RecordedEvents, install_events, synthetic_config};

  use super::*;

  /// The fields every reading carries; the `mi_` fields join them in a mimalloc build.
  const READING_FIELDS: [&str; 10] = [
    "events_cache_sessions",
    "events_cache_events",
    "metadata_cache_entries",
    "task_state_tail_cache_entries",
    "activity_cache_entries",
    "run_facts_by_session_entries",
    "aggregators_entries",
    "node_facts_cache_entries",
    "vm_rss_kb",
    "vm_hwm_kb",
  ];

  #[cfg(feature = "use-mimalloc")]
  const ALLOCATOR_FIELDS: [&str; 4] =
    ["mi_current_commit_bytes", "mi_peak_commit_bytes", "mi_current_rss_bytes", "mi_peak_rss_bytes"];
  #[cfg(not(feature = "use-mimalloc"))]
  const ALLOCATOR_FIELDS: [&str; 0] = [];

  fn fixture_store(home: &Path) -> Arc<Store> {
    let registry = Arc::new(crate::packages::registry().expect("the listed packages register"));
    let cfg = synthetic_config(home);
    Arc::new(crate::store_setup::create(cfg, registry).expect("the store opens"))
  }

  #[test]
  fn the_switch_is_on_unless_it_is_0_or_false_and_another_value_is_an_error() {
    assert_eq!(enabled_from_value(Err(VarError::NotPresent)), Ok(true));
    assert_eq!(enabled_from_value(Ok("1".to_string())), Ok(true));
    assert_eq!(enabled_from_value(Ok("0".to_string())), Ok(false));
    assert_eq!(enabled_from_value(Ok(" FALSE ".to_string())), Ok(false));
    assert!(enabled_from_value(Ok("no".to_string())).is_err());
  }

  #[test]
  fn a_reading_logs_every_field_as_a_number() {
    let home = tempfile::tempdir().expect("a scratch home");
    let store = fixture_store(home.path());
    let recorded = RecordedEvents::default();
    let _capture = install_events(Arc::new(recorded.clone()));

    log_reading(&store);

    let events = recorded.events();
    assert_eq!(events.len(), 1, "one reading logs one event");
    let fields = READING_FIELDS.iter().chain(ALLOCATOR_FIELDS.iter());
    for field in fields {
      let value = events[0].get(*field).unwrap_or_else(|| panic!("the reading logs {field}"));
      value.parse::<u64>().unwrap_or_else(|error| panic!("{field} is numeric, got {value}: {error}"));
    }
  }

  #[test]
  fn a_switch_turned_off_starts_no_reading() {
    let home = tempfile::tempdir().expect("a scratch home");
    let store = fixture_store(home.path());
    assert!(start(store, false).is_none());
  }
}
