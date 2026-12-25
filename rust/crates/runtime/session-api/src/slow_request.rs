//! The `slow_request` line: where a slow read of the session list, the task tree or the live count spent its time.

use std::time::{Duration, Instant};

use axum::http::Uri;
use charliebot_core::timefmt::duration_millis;
use charliebot_store::request_probe::{self, RequestProbe};
use charliebot_store::{StoreError, StoreResult};
use nix::sys::resource::{UsageWho, getrusage};

use crate::route_support::query_pairs;

/// A request above this queue and work time writes the line.
const SLOW_REQUEST: Duration = Duration::from_secs(1);

/// The query keys the line carries. Every other key stays out of the log, so a credential in a query never reaches it.
const LOGGED_QUERY_KEYS: [&str; 3] = ["parent_id", "ids", "compact"];

/// [`blocking_store`](crate::route_support::blocking_store) for the request at `uri`, writing one `slow_request` line
/// when the queue for a blocking thread plus the work exceeds [`SLOW_REQUEST`].
///
/// The line is written on the blocking thread, so it survives a client that gave up, and reading `/proc` there blocks
/// no runtime worker.
pub(crate) async fn blocking_store_logged<T, F>(uri: &Uri, work: F) -> StoreResult<T>
where
  T: Send + 'static,
  F: FnOnce() -> StoreResult<T> + Send + 'static,
{
  let uri = uri.clone();
  let queued = Instant::now();
  tokio::task::spawn_blocking(move || {
    let queue = queued.elapsed();
    let faults_before = thread_major_faults();
    let (result, probe) = request_probe::collect(work);
    let total = queued.elapsed();
    if total > SLOW_REQUEST {
      let major_faults = thread_major_faults() - faults_before;
      log_line(&uri, total, queue, major_faults, &probe);
    }
    result
  })
  .await
  .map_err(|error| StoreError::new(error.to_string()))?
}

/// The major page faults this thread has taken.
fn thread_major_faults() -> i64 {
  getrusage(UsageWho::RUSAGE_THREAD)
    .expect("getrusage accepts RUSAGE_THREAD on Linux")
    .major_page_faults()
}

fn log_line(uri: &Uri, total: Duration, queue: Duration, major_faults: i64, probe: &RequestProbe) {
  let query = query_pairs(uri)
    .filter(|(key, _)| LOGGED_QUERY_KEYS.contains(&key.as_ref()))
    .map(|(key, value)| format!("{key}={value}"))
    .collect::<Vec<_>>()
    .join("&");
  let millis = |lap: Option<Duration>| lap.map(duration_millis);
  // The verdicts' itemized reads come out of the state time, and what the verdicts leave of the
  // computation is the remainder, so the four parts add up to `page_compute_ms`. A computation that
  // read nothing of a kind reports that part as zero.
  let part = |lap: Option<Duration>| probe.page_compute.map(|_| lap.unwrap_or_default());
  let records = part(probe.page_run_records_ms);
  let history = part(probe.page_history_ms);
  let verdict = probe.page_verdict_ms.unwrap_or_default();
  let page_state =
    part(Some(verdict.saturating_sub(records.unwrap_or_default() + history.unwrap_or_default())));
  let page_rest = probe.page_compute.map(|compute| compute.saturating_sub(verdict));
  tracing::warn!(
    target: "charliebot_session_api",
    path = uri.path(),
    query,
    total_ms = duration_millis(total),
    blocking_queue_ms = duration_millis(queue),
    tree_flight_wait_ms = millis(probe.tree_flight_wait),
    tree_patch_merge_ms = millis(probe.tree_patch_merge),
    tree_rows_lock_wait_ms = millis(probe.tree_rows_lock_wait),
    page_compute_ms = millis(probe.page_compute),
    page_run_records_ms = millis(records),
    page_history_ms = millis(history),
    page_state_ms = millis(page_state),
    page_compute_rest_ms = millis(page_rest),
    history_stat_ms = millis(probe.history_stat_ms),
    history_stat_files = probe.history_stat_files,
    history_stat_max_ms = millis(probe.history_stat_max_ms),
    sessions_visited = probe.sessions_visited,
    history_reads = probe.history_reads,
    held_run_reasons_ms = millis(probe.held_run_reasons),
    metas_snapshot_ms = millis(probe.metas_snapshot),
    metas_assembly_ms = millis(probe.metas_assembly),
    metas_dir_list_ms = millis(probe.metas_dir_list),
    metas_stat_ms = millis(probe.metas_stat),
    metas_read_ms = millis(probe.metas_read),
    metas_cache_lock_wait_ms = millis(probe.metas_cache_lock_wait),
    metas_memo_hit = probe.metas_memo_hit,
    archived_ids_ms = millis(probe.archived_ids),
    subtree_roots_ms = millis(probe.subtree_roots),
    memo_lock_wait_ms = millis(probe.memo_lock_wait),
    row_list_ms = millis(probe.row_list),
    sidebar_state_ms = millis(probe.sidebar_state),
    sidebar_signatures_ms = millis(probe.sidebar_signatures),
    sidebar_probes_ms = millis(probe.sidebar_probes),
    sidebar_probe_max_ms = millis(probe.sidebar_probe_max),
    sidebar_probe_session = probe.sidebar_probe_session,
    sidebar_probe_led = probe.sidebar_probe_led,
    sidebar_probe_flight_wait_ms = millis(probe.sidebar_probe_flight_wait),
    sidebar_probe_triggers_ms = millis(probe.sidebar_probe_triggers),
    sidebar_probe_contributions_ms = millis(probe.sidebar_probe_contributions),
    sidebar_probe_task_tree_ms = millis(probe.sidebar_probe_task_tree),
    sidebar_probe_cpu_ms = millis(probe.sidebar_probe_cpu),
    sidebar_rows_probed = probe.sidebar_rows_probed,
    sidebar_history_bytes = probe.sidebar_history_bytes,
    sequence_fields_ms = millis(probe.sequence_fields),
    row_render_ms = millis(probe.row_render),
    body_compress_ms = millis(probe.body_compress),
    live_count_rows_ms = millis(probe.live_count_rows),
    tree_page_memo_hit = probe.tree_page_memo_hit,
    tree_page_shared_hit = probe.tree_page_shared_hit,
    live_count_memo_hit = probe.live_count_memo_hit,
    corpus_memo_hit = probe.corpus_memo_hit,
    rows_memo_hit = probe.rows_memo_hit,
    listing_body_memo_hit = probe.listing_body_memo_hit,
    major_faults,
    io_pressure = pressure("/proc/pressure/io"),
    cpu_pressure = pressure("/proc/pressure/cpu"),
    "slow_request"
  );
}

/// The 10-second averages of one pressure file, as `some=1.23 full=0.45`, or `unavailable` on a kernel without
/// pressure accounting.
fn pressure(path: &str) -> String {
  let Ok(text) = std::fs::read_to_string(path) else {
    return "unavailable".to_string();
  };
  text
    .lines()
    .filter_map(|line| {
      let mut words = line.split_whitespace();
      let kind = words.next()?;
      let average = words.find_map(|word| word.strip_prefix("avg10="))?;
      Some(format!("{kind}={average}"))
    })
    .collect::<Vec<_>>()
    .join(" ")
}

#[cfg(test)]
mod tests {
  use std::collections::BTreeMap;
  use std::sync::mpsc;
  use std::sync::{Arc, Mutex};
  use std::thread;

  use axum::body::Body;
  use axum::http::{Request, StatusCode};
  use charliebot_core::test_support::{EventSink, install_events};
  use tower::ServiceExt;
  use tracing::Event;
  use tracing::field::{Field, Visit};

  use charliebot_store::metadata::TaskProfile;

  use super::SLOW_REQUEST;
  use crate::test_support::{create_node, feature_context};

  type Fields = BTreeMap<String, String>;

  #[derive(Default)]
  struct Lines(Mutex<Vec<Fields>>);

  struct Record<'a>(&'a mut Fields);

  impl Visit for Record<'_> {
    fn record_str(&mut self, field: &Field, value: &str) {
      self.0.insert(field.name().to_string(), value.to_string());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
      self.0.insert(field.name().to_string(), format!("{value:?}"));
    }
  }

  impl EventSink for Lines {
    fn event(&self, event: &Event<'_>) {
      let mut fields = Fields::new();
      event.record(&mut Record(&mut fields));
      if fields.get("message").is_some_and(|name| name == "slow_request") {
        self.0.lock().expect("the lines lock").push(fields);
      }
    }
  }

  /// A runtime whose blocking threads send their `slow_request` lines to `lines`.
  fn capturing_runtime(lines: &Arc<Lines>) -> tokio::runtime::Runtime {
    let sink = Arc::clone(lines);
    // The line is written on a blocking thread, and a capture covers the thread that installs it.
    tokio::runtime::Builder::new_current_thread()
      .enable_all()
      .on_thread_start(move || std::mem::forget(install_events(sink.clone())))
      .build()
      .expect("the runtime builds")
  }

  // The slow request has to outlast SLOW_REQUEST, which is past the unit-test time limit.
  #[test]
  #[ignore = "integration"]
  fn a_slow_request_logs_its_wait_points_and_a_fast_one_logs_nothing() {
    let lines = Arc::new(Lines::default());
    let runtime = capturing_runtime(&lines);
    let (_home, handles) = feature_context();
    let app = crate::routes::routes(&handles);
    runtime.block_on(create_node(&handles.features.store, "slow-node", None, TaskProfile::Manager));
    let get = || {
      let request =
        Request::get("/api/sessions/tree?token=hunter2&compact=1").body(Body::empty()).unwrap();
      let response = runtime.block_on(app.clone().oneshot(request)).expect("the route answers");
      assert_eq!(response.status(), StatusCode::OK);
    };

    let (held, locked) = mpsc::channel();
    let store = Arc::clone(&handles.features.store);
    let holder = thread::spawn(move || {
      store.with_tree_page_locked_for_test(None, || {
        held.send(()).expect("the test waits for the lock");
        thread::sleep(SLOW_REQUEST * 3 / 2);
      });
    });
    locked.recv().expect("the holder takes the lock");
    get();
    holder.join().expect("the holder ends");
    get();

    let lines = lines.0.lock().expect("the lines lock");
    assert_eq!(lines.len(), 1, "only the slow request writes a line: {lines:?}");
    let line = &lines[0];
    let number = |name: &str| line[name].parse::<u64>().expect(name);
    assert!(number("total_ms") >= 1000, "{line:?}");
    assert!(number("tree_rows_lock_wait_ms") >= 1000, "{line:?}");
    assert_eq!(line["query"], "compact=1", "{line:?}");
    assert_eq!(line["tree_page_memo_hit"], "false", "{line:?}");
    assert_eq!(line["tree_page_shared_hit"], "false", "{line:?}");
    for name in [
      "blocking_queue_ms",
      "page_compute_ms",
      "page_run_records_ms",
      "page_history_ms",
      "page_state_ms",
      "page_compute_rest_ms",
      "history_stat_ms",
      "history_stat_files",
      "history_stat_max_ms",
      "sessions_visited",
      "history_reads",
      "held_run_reasons_ms",
      "major_faults",
      "io_pressure",
      "cpu_pressure",
    ] {
      assert!(line.contains_key(name), "{name} is missing: {line:?}");
    }
    assert!(number("history_stat_files") >= 1, "{line:?}");
    let parts = number("page_run_records_ms")
      + number("page_history_ms")
      + number("page_state_ms")
      + number("page_compute_rest_ms");
    let compute = number("page_compute_ms");
    assert!(parts + 5 >= compute && parts <= compute + 5, "{line:?}");
  }

  // Each request outlasts SLOW_REQUEST, which is past the unit-test time limit.
  #[test]
  #[ignore = "integration"]
  fn a_slow_session_list_and_live_count_log_phases_that_account_for_the_total() {
    let lines = Arc::new(Lines::default());
    let runtime = capturing_runtime(&lines);
    let (_home, handles) = feature_context();
    let get = |app: axum::Router, path: &str| {
      let request =
        Request::get(path).header("accept-encoding", "gzip").body(Body::empty()).unwrap();
      let response = runtime.block_on(app.oneshot(request)).expect("the route answers");
      assert_eq!(response.status(), StatusCode::OK);
    };

    hold_while(crate::listing::with_page_corpus_memo_locked_for_test, || {
      get(crate::routes::routes(&handles), "/api/sessions/");
    });
    hold_while(crate::concurrency::with_live_count_memo_locked_for_test, || {
      get(crate::concurrency::routes(&handles), "/api/concurrency/now");
    });

    let lines = lines.0.lock().expect("the lines lock");
    assert_eq!(lines.len(), 2, "{lines:?}");
    let shared = [
      "metas_snapshot_ms",
      "archived_ids_ms",
      "subtree_roots_ms",
      "memo_lock_wait_ms",
      "row_list_ms",
      "sidebar_state_ms",
    ];
    let own: [&[&str]; 2] =
      [&["sequence_fields_ms", "row_render_ms", "body_compress_ms"], &["live_count_rows_ms"]];
    for (line, own) in lines.iter().zip(own) {
      let number = |name: &str| {
        line
          .get(name)
          .unwrap_or_else(|| panic!("{name} is missing: {line:?}"))
          .parse::<u64>()
          .expect(name)
      };
      let summed: Vec<u64> = shared.iter().chain(own).map(|name| number(name)).collect();
      let phases: u64 = summed.iter().sum();
      assert!(number("memo_lock_wait_ms") >= 1000, "{line:?}");
      assert!(phases + number("blocking_queue_ms") + 250 >= number("total_ms"), "{line:?}");
      // The line rounds each phase and the total on their own, half a millisecond each at most.
      let rounding = summed.len().div_ceil(2) as u64;
      assert!(phases <= number("total_ms") + rounding, "{line:?}");
    }
  }

  /// Run `request` while another thread holds a lock through `with_locked` for longer than [`SLOW_REQUEST`].
  fn hold_while(
    with_locked: impl FnOnce(Box<dyn FnOnce()>) + Send + 'static,
    request: impl FnOnce(),
  ) {
    let (held, locked) = mpsc::channel();
    let holder = thread::spawn(move || {
      with_locked(Box::new(move || {
        held.send(()).expect("the test waits for the lock");
        thread::sleep(SLOW_REQUEST * 3 / 2);
      }));
    });
    locked.recv().expect("the holder takes the lock");
    request();
    holder.join().expect("the holder ends");
  }
}
