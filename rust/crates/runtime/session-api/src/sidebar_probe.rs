//! One sidebar row's probe and the timing a slow request's line reports for the slowest row.
//!
//! [`probe_row`] runs the row's probe through the shared-probe flight and measures the call: wall and
//! thread-CPU time, the flight's leader-or-waiter outcome and wait, and each probe step's wall time.
//! [`note_slowest_probe`] writes the slowest row's numbers to the request's armed record, and
//! [`event_with_sidebar_probe`](crate::event_with_sidebar_probe) logs them, so the `slow_request` and
//! `page_load_phases` lines say where the slowest probe spent its time.

use std::time::{Duration, Instant};

use charliebot_services::RuntimeHooks;
use charliebot_store::layout;
use charliebot_store::metadata::{HAS_PENDING_TRIGGER, NEXT_TRIGGER_AT, PENDING_TRIGGER_COUNT};
use charliebot_store::request_probe::note;
use charliebot_store::sidebar_state::{
  HAS_PENDING_PLAN_APPROVAL, HAS_WAITING_ITEMS, KEEP_IMPROVING, QUOTA_PACED, TASK_TREE_ACTIVITY,
};
use charliebot_store::{Store, StoreResult};
use nix::time::{ClockId, clock_gettime};
use serde_json::{Map, Value, json};

use crate::probe_flight::{self, FlightTiming};

/// One `tracing` event carrying the slowest-row probe fields of a `RequestProbe`, between the `head`
/// arguments (target and level) and the `tail` fields and message.
///
/// A non-empty `sigil` formats each probe field: `[?]` writes an unset one as `None`, and `[]` omits it.
#[macro_export]
macro_rules! event_with_sidebar_probe {
  ({$($head:tt)*}, [$($sigil:tt)?], $probe:expr, {$($tail:tt)*}) => {{
    let probe: &::charliebot_store::request_probe::RequestProbe = &$probe;
    let millis = |lap: Option<::std::time::Duration>| lap.map(::charliebot_core::timefmt::duration_millis);
    ::tracing::event!(
      $($head)*
      sidebar_probe_max_ms = $($sigil)? millis(probe.sidebar_probe_max),
      sidebar_probe_session = $($sigil)? probe.sidebar_probe_session.as_deref(),
      sidebar_probe_led = $($sigil)? probe.sidebar_probe_led,
      sidebar_probe_flight_wait_ms = $($sigil)? millis(probe.sidebar_probe_flight_wait),
      sidebar_probe_triggers_ms = $($sigil)? millis(probe.sidebar_probe_triggers),
      sidebar_probe_contributions_ms = $($sigil)? millis(probe.sidebar_probe_contributions),
      sidebar_probe_task_tree_ms = $($sigil)? millis(probe.sidebar_probe_task_tree),
      sidebar_probe_cpu_ms = $($sigil)? millis(probe.sidebar_probe_cpu),
      $($tail)*
    )
  }};
}

/// The wall time of each probe step, for the slowest row's log fields.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ProbeSteps {
  /// Reading the session's trigger files.
  pub(crate) triggers: Duration,
  /// The sidebar contributions' `row_flags` reads.
  pub(crate) contributions: Duration,
  /// The task-tree activity derivation.
  pub(crate) task_tree: Duration,
}

/// One probed row's timing as the thread that ran it measured it, carried back to the request thread.
pub(crate) struct RowProbe {
  /// The probed row's session.
  pub(crate) session_id: String,
  /// Wall time of the `probe_flight::shared` call.
  pub(crate) wall: Duration,
  /// CPU time the calling thread used over the same window.
  pub(crate) cpu: Duration,
  /// How the call ended in the probe flight.
  pub(crate) flight: FlightTiming,
  /// The history bytes the probing thread read over the same window.
  pub(crate) history_bytes: u64,
  /// Each probe step's wall time; `None` when this thread ran no probe.
  pub(crate) steps: Option<ProbeSteps>,
  /// The probe's snapshot, or its error.
  pub(crate) result: StoreResult<Map<String, Value>>,
}

/// The CPU time the calling thread has used, so a probe's wall time reads as work or as wait.
fn thread_cpu_time() -> Duration {
  clock_gettime(ClockId::CLOCK_THREAD_CPUTIME_ID).expect("Linux has a thread CPU clock").into()
}

/// One row's probe through the shared flight, with the timing the slow-request line reports.
pub(crate) fn probe_row(
  store: &Store,
  registry: &RuntimeHooks,
  session_id: &str,
  signature: &[Value],
) -> RowProbe {
  let started = Instant::now();
  let cpu_started = thread_cpu_time();
  let history_bytes_before = charliebot_store::thread_history_read_bytes();
  let mut steps = ProbeSteps::default();
  let mut ran_probe = false;
  let shared = probe_flight::shared(store, session_id, signature, || {
    ran_probe = true;
    probe_steps(store, registry, session_id, &mut steps)
  });
  RowProbe {
    session_id: session_id.to_string(),
    wall: started.elapsed(),
    cpu: thread_cpu_time().saturating_sub(cpu_started),
    flight: shared.timing,
    history_bytes: charliebot_store::thread_history_read_bytes() - history_bytes_before,
    steps: ran_probe.then_some(steps),
    result: shared.result,
  }
}

/// The row's probe with no timing kept, for callers that report none.
pub(crate) fn probe(
  store: &Store,
  registry: &RuntimeHooks,
  session_id: &str,
) -> StoreResult<Map<String, Value>> {
  probe_steps(store, registry, session_id, &mut ProbeSteps::default())
}

/// Add the slowest row's session id, probe flight role, flight wait, steps and thread CPU to this thread's armed
/// request record.
pub(crate) fn note_slowest_probe(rows: &[RowProbe]) {
  let Some(row) = rows.iter().max_by_key(|row| row.wall) else {
    return;
  };
  note(|probe| {
    probe.sidebar_probe_session = Some(row.session_id.clone());
    probe.sidebar_probe_led = Some(row.flight.led);
    probe.sidebar_probe_flight_wait = Some(row.flight.waited);
    probe.sidebar_probe_cpu = Some(row.cpu);
    if let Some(steps) = row.steps {
      probe.sidebar_probe_triggers = Some(steps.triggers);
      probe.sidebar_probe_contributions = Some(steps.contributions);
      probe.sidebar_probe_task_tree = Some(steps.task_tree);
    }
  });
}

/// The row's sidebar fields — trigger files, contribution flags and task-tree activity — with each
/// step's wall time added to `steps`.
fn probe_steps(
  store: &Store,
  registry: &RuntimeHooks,
  session_id: &str,
  steps: &mut ProbeSteps,
) -> StoreResult<Map<String, Value>> {
  let session_dir = store.session_dir(session_id);
  let triggers_dir = layout::triggers_dir(&session_dir);
  let trigger_started = Instant::now();
  let (pending_count, next_trigger) =
    charliebot_store::trigger_files::pending_trigger_state(&triggers_dir);
  let (sidebar_count, _) = charliebot_store::trigger_files::sidebar_trigger_state(&triggers_dir);
  steps.triggers = trigger_started.elapsed();
  let contribution_started = Instant::now();
  let mut pending_plan_approval = false;
  let mut waiting_items = false;
  let mut keep_improving = false;
  let mut quota_paced = false;
  for contribution in registry.sidebar_contributions() {
    for (name, value) in contribution.row_flags(store, session_id) {
      match name {
        HAS_PENDING_PLAN_APPROVAL => pending_plan_approval |= value,
        HAS_WAITING_ITEMS => waiting_items |= value,
        KEEP_IMPROVING => keep_improving |= value,
        QUOTA_PACED => quota_paced |= value,
        // A contribution may name a flag that this row does not show, so other names are skipped.
        _ => {}
      }
    }
  }
  steps.contributions = contribution_started.elapsed();
  let task_tree_started = Instant::now();
  let activity = store.task_tree_activity(session_id);
  steps.task_tree = task_tree_started.elapsed();
  let activity = activity?;
  let mut snapshot = Map::new();
  snapshot.insert(HAS_PENDING_TRIGGER.to_string(), Value::Bool(pending_count > 0));
  snapshot.insert(PENDING_TRIGGER_COUNT.to_string(), Value::from(sidebar_count));
  snapshot.insert(
    NEXT_TRIGGER_AT.to_string(),
    next_trigger.map_or(Value::Null, |value| json!(value.to_str())),
  );
  snapshot.insert(HAS_PENDING_PLAN_APPROVAL.to_string(), Value::Bool(pending_plan_approval));
  snapshot.insert(HAS_WAITING_ITEMS.to_string(), Value::Bool(waiting_items));
  snapshot.insert(KEEP_IMPROVING.to_string(), Value::Bool(keep_improving));
  snapshot.insert(QUOTA_PACED.to_string(), Value::Bool(quota_paced));
  snapshot.insert(
    TASK_TREE_ACTIVITY.to_string(),
    json!([activity.has_running_tasks, activity.work_state]),
  );
  Ok(snapshot)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn the_probe_detail_names_a_leader_and_a_waiter() {
    let row =
      |wall_ms: u64, led: bool, waited_ms: u64, cpu_ms: u64, steps: Option<ProbeSteps>| RowProbe {
        session_id: format!("row-{wall_ms}"),
        wall: Duration::from_millis(wall_ms),
        cpu: Duration::from_millis(cpu_ms),
        flight: probe_flight::FlightTiming { led, waited: Duration::from_millis(waited_ms) },
        history_bytes: 0,
        steps,
        result: Ok(Map::new()),
      };
    let leader = || row(4, true, 0, 4, Some(ProbeSteps::default()));
    let waiter = || row(12, false, 11, 0, None);

    let (_, probe) = charliebot_store::request_probe::collect(|| note_slowest_probe(&[leader()]));
    assert_eq!(probe.sidebar_probe_led, Some(true));
    assert_eq!(probe.sidebar_probe_flight_wait, Some(Duration::ZERO));
    assert_eq!(probe.sidebar_probe_cpu, Some(Duration::from_millis(4)));
    assert_eq!(probe.sidebar_probe_triggers, Some(Duration::ZERO));
    assert_eq!(probe.sidebar_probe_contributions, Some(Duration::ZERO));
    assert_eq!(probe.sidebar_probe_task_tree, Some(Duration::ZERO));

    // The waiter is the slowest row: its flight wait and near-zero CPU say it waited, and a probe
    // it never ran leaves the step fields unset.
    let (_, probe) =
      charliebot_store::request_probe::collect(|| note_slowest_probe(&[leader(), waiter()]));
    assert_eq!(probe.sidebar_probe_session.as_deref(), Some("row-12"));
    assert_eq!(probe.sidebar_probe_led, Some(false));
    assert_eq!(probe.sidebar_probe_flight_wait, Some(Duration::from_millis(11)));
    assert_eq!(probe.sidebar_probe_cpu, Some(Duration::ZERO));
    assert_eq!(probe.sidebar_probe_triggers, None);
    assert_eq!(probe.sidebar_probe_contributions, None);
    assert_eq!(probe.sidebar_probe_task_tree, None);
  }
}
