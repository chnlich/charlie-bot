//! The reservation table: the headroom that each live run holds on its quota bucket while the run is alive.
//!
//! A run that starts on a bucket holds a [`ReservationHandle`]. The table keeps a weak reference to the handle. A hold
//! counts while its handle lives and its placement is younger than [`RESERVATION_HOLD`]. Dropping the handle when the
//! run ends releases the hold at once, and a hold past its time limit stops counting even while its handle lives.
//!
//! A selection that picks a login before its run launches writes a pending hold under the session's key, and
//! [`ReservationTable::reserve_promoting`] turns that pending hold into the run's handle under the same lock. A pending
//! hold counts for [`PENDING_HOLD_TTL`] and is released at once when the run launches or its key is taken.
//!
//! The table stays in memory. A reservation belongs to a running process: a restart drops the table, and a recovered
//! run takes its hold back with [`ReservationTable::reattach_hold`].
//!
//! A handle of a keyed round also marks its login as in use while the round lives:
//! [`ReservationTable::live_keyed_buckets`] lists those buckets whatever the placement's age, and
//! ignores the switch, because a renewal of that login would revoke the token the round runs on.
//!
//! The switch `ENABLE_HERD_RESERVATION` (read by [`herd_reservation_enabled`]) controls only the headroom and the count
//! that the table reports. With the switch off the table still tracks each run and each pending hold, and
//! [`ReservationTable::reserved_headroom`] and [`ReservationTable::reserved_count`] read `0`, so the selection reads the
//! same structure either way.

use std::env::VarError;
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use anyhow::anyhow;
use charliebot_core::slot::QuotaBucketKey;
use charliebot_core::utc_datetime::UtcDateTime;
use time::Duration;

/// The switch that turns the herd reservation's headroom on. Unset means on; `1` or `true` mean on, and `0` or `false`
/// mean off, in any case.
pub const ENABLE_HERD_RESERVATION: &str = "ENABLE_HERD_RESERVATION";

/// The share of a bucket's headroom that each live run holds back while it runs.
pub const RESERVED_HEADROOM_PER_RUN: f64 = 0.05;

/// How long a placement's hold counts from the moment it was placed, even while its handle lives.
pub const RESERVATION_HOLD: Duration = Duration::minutes(30);

/// How long a pending hold counts from the moment a selection wrote it. A launch that does not follow the selection
/// leaves the hold to expire on its own.
pub const PENDING_HOLD_TTL: Duration = Duration::seconds(60);

/// The pending-hold key of a session's run: the key the dispatch and the launch of a session share.
pub fn session_hold_key(session_id: &str) -> String {
  format!("session:{session_id}")
}

/// The pending-hold key of a relay run: the key of one run's move to another login.
pub fn relay_hold_key(run_key: &str) -> String {
  format!("relay:{run_key}")
}

/// Read the herd reservation switch from the environment. A value that is not one of the four spellings is an error,
/// so a typo does not leave the switch at its default.
pub fn herd_reservation_enabled() -> anyhow::Result<bool> {
  match std::env::var(ENABLE_HERD_RESERVATION) {
    Ok(value) => parse_herd_reservation(Some(&value)),
    Err(VarError::NotPresent) => Ok(true),
    Err(error) => Err(anyhow!("{ENABLE_HERD_RESERVATION} is not valid text: {error}")),
  }
}

/// The switch's value for a raw setting, `None` when the variable is unset.
pub fn parse_herd_reservation(value: Option<&str>) -> anyhow::Result<bool> {
  let Some(value) = value else { return Ok(true) };
  match value.trim().to_ascii_lowercase().as_str() {
    "1" | "true" => Ok(true),
    "0" | "false" => Ok(false),
    other => Err(anyhow!("{ENABLE_HERD_RESERVATION} must be 0, false, 1 or true, got {other:?}")),
  }
}

/// One run's hold on one bucket. Dropping the handle releases the hold. `keyed` marks a run that is
/// a keyed round.
#[derive(Debug)]
pub struct ReservationHandle {
  bucket: QuotaBucketKey,
  run_id: String,
  placed_at: UtcDateTime,
  keyed: bool,
}

/// A selection's hold on one bucket, written before its run launches. It is keyed by the dispatch's own key, so the
/// launch that follows the dispatch takes exactly this hold.
#[derive(Debug)]
struct PendingHold {
  bucket: QuotaBucketKey,
  hold_key: String,
  placed_at: UtcDateTime,
}

/// The table's mutable state, behind one mutex: the run holds and the pending holds.
#[derive(Debug, Default)]
struct Holds {
  handles: Vec<Weak<ReservationHandle>>,
  pending: Vec<PendingHold>,
}

/// The live holds of every run, on every bucket, and the pending holds of the selections not yet launched.
#[derive(Debug)]
pub struct ReservationTable {
  /// Whether the headroom counts: the value of [`herd_reservation_enabled`] at startup.
  enabled: bool,
  holds: Mutex<Holds>,
  /// Serializes a selection's read of the holds, its choice of a login and its pending hold. It guards no data of its own,
  /// and no guard it returns is held across an await.
  select_lock: Mutex<()>,
}

impl ReservationTable {
  /// An empty table whose headroom counts when `enabled` is set.
  pub fn new(enabled: bool) -> Self {
    Self { enabled, holds: Mutex::new(Holds::default()), select_lock: Mutex::new(()) }
  }

  /// The lock that one selection holds from its read of the holds through its pending hold.
  pub fn lock_selection(&self) -> MutexGuard<'_, ()> {
    self.select_lock.lock().expect("the selection lock is not poisoned")
  }

  /// Hold `bucket` for `run_id` from `now`, and return the run's handle. `keyed` names a keyed
  /// round. A run's earlier hold is released, because a run counts only on the bucket it runs on
  /// now. A pending hold with `pending_hold_key` is consumed in the same step: its key is matched
  /// exactly, and a key with no pending hold is not an error. A dispatch that never wrote the key,
  /// such as a keep of the current login, leaves the other pending holds alone.
  pub fn reserve_promoting(
    &self,
    bucket: &QuotaBucketKey,
    run_id: &str,
    keyed: bool,
    pending_hold_key: Option<&str>,
    now: UtcDateTime,
  ) -> Arc<ReservationHandle> {
    let mut holds = self.holds();
    holds.handles.retain(|weak| weak.upgrade().is_none_or(|handle| handle.run_id != run_id));
    if let Some(key) = pending_hold_key {
      holds.pending.retain(|pending| pending.hold_key != key);
    }
    let handle = Arc::new(ReservationHandle {
      bucket: bucket.clone(),
      run_id: run_id.to_string(),
      placed_at: now,
      keyed,
    });
    holds.handles.push(Arc::downgrade(&handle));
    handle
  }

  /// Take back the hold of a run that a restart recovered. The hold counts from `now`, the moment it is reattached.
  pub fn reattach_hold(
    &self,
    bucket: &QuotaBucketKey,
    run_id: &str,
    keyed: bool,
    now: UtcDateTime,
  ) -> Arc<ReservationHandle> {
    self.reserve_promoting(bucket, run_id, keyed, None, now)
  }

  /// The buckets of the keyed rounds whose handles live, whatever their placement's age. A keyed
  /// round keeps its login while it runs, so the hold's time limit and the switch do not apply
  /// here.
  pub fn live_keyed_buckets(&self) -> Vec<QuotaBucketKey> {
    let mut holds = self.holds();
    holds.handles.retain(|weak| weak.strong_count() > 0);
    holds
      .handles
      .iter()
      .filter_map(Weak::upgrade)
      .filter(|handle| handle.keyed)
      .map(|handle| handle.bucket.clone())
      .collect()
  }

  /// Write the pending hold of `hold_key` on `bucket` at `now`. A pending hold already written under the same key, on any
  /// bucket, is replaced, so one key holds at most one bucket.
  pub fn upsert_pending(&self, bucket: &QuotaBucketKey, hold_key: String, now: UtcDateTime) {
    let mut holds = self.holds();
    holds
      .pending
      .retain(|pending| is_pending_live(pending.placed_at, now) && pending.hold_key != hold_key);
    holds.pending.push(PendingHold { bucket: bucket.clone(), hold_key, placed_at: now });
  }

  /// The headroom that the holds on `bucket` take at `now`, not counting the pending hold of `exclude_key`: the live
  /// handles and the unexpired pending holds, [`RESERVED_HEADROOM_PER_RUN`] each. The result is `0.0` when the switch is
  /// off.
  pub fn reserved_headroom_excluding(
    &self,
    bucket: &QuotaBucketKey,
    exclude_key: Option<&str>,
    now: UtcDateTime,
  ) -> f64 {
    RESERVED_HEADROOM_PER_RUN * self.count_holds(bucket, exclude_key, now) as f64
  }

  /// The headroom that the holds on `bucket` take at `now`, counting every pending hold.
  pub fn reserved_headroom(&self, bucket: &QuotaBucketKey, now: UtcDateTime) -> f64 {
    self.reserved_headroom_excluding(bucket, None, now)
  }

  /// The number of holds on `bucket` at `now`: the live handles and the unexpired pending holds. `0` when the switch is
  /// off.
  pub fn reserved_count(&self, bucket: &QuotaBucketKey, now: UtcDateTime) -> usize {
    self.count_holds(bucket, None, now)
  }

  fn count_holds(
    &self,
    bucket: &QuotaBucketKey,
    exclude_key: Option<&str>,
    now: UtcDateTime,
  ) -> usize {
    let mut holds = self.holds();
    holds.handles.retain(|weak| weak.strong_count() > 0);
    holds.pending.retain(|pending| is_pending_live(pending.placed_at, now));
    if !self.enabled {
      return 0;
    }
    let live = holds
      .handles
      .iter()
      .filter_map(Weak::upgrade)
      .filter(|handle| &handle.bucket == bucket && is_hold_live(handle.placed_at, now))
      .count();
    let pending = holds
      .pending
      .iter()
      .filter(|pending| &pending.bucket == bucket && exclude_key != Some(pending.hold_key.as_str()))
      .count();
    live + pending
  }

  fn holds(&self) -> MutexGuard<'_, Holds> {
    self.holds.lock().expect("the reservation table is not poisoned")
  }
}

/// Whether a pending hold placed at `placed_at` still counts at `now`.
fn is_pending_live(placed_at: UtcDateTime, now: UtcDateTime) -> bool {
  now.into_inner() - placed_at.into_inner() < PENDING_HOLD_TTL
}

/// Whether a placement placed at `placed_at` still counts toward headroom at `now`. A live handle
/// past this time keeps its keyed mark, which [`ReservationTable::live_keyed_buckets`] reads.
fn is_hold_live(placed_at: UtcDateTime, now: UtcDateTime) -> bool {
  now.into_inner() - placed_at.into_inner() < RESERVATION_HOLD
}

#[cfg(test)]
mod tests {
  use super::*;

  fn at(text: &str) -> UtcDateTime {
    UtcDateTime::parse(text).unwrap()
  }

  fn bucket(login: &str) -> QuotaBucketKey {
    QuotaBucketKey::Account { provider: "claude".into(), account: login.into(), scope: "*".into() }
  }

  #[test]
  fn a_run_holds_five_percent_until_its_handle_drops() {
    let table = ReservationTable::new(true);
    let now = at("2026-12-04T10:00:00Z");
    let handle = table.reserve_promoting(&bucket("ext-1"), "run-a", false, None, now);
    assert_eq!(table.reserved_headroom(&bucket("ext-1"), now), RESERVED_HEADROOM_PER_RUN);
    drop(handle);
    assert_eq!(
      table.reserved_headroom(&bucket("ext-1"), now),
      0.0,
      "the RAII drop releases the hold"
    );
  }

  #[test]
  fn a_hold_expires_thirty_minutes_after_its_placement_even_while_its_handle_lives() {
    let table = ReservationTable::new(true);
    let placed = at("2026-12-04T10:00:00Z");
    let _handle = table.reserve_promoting(&bucket("ext-1"), "run-a", false, None, placed);
    assert_eq!(
      table.reserved_headroom(&bucket("ext-1"), at("2026-12-04T10:29:59Z")),
      RESERVED_HEADROOM_PER_RUN
    );
    assert_eq!(table.reserved_headroom(&bucket("ext-1"), at("2026-12-04T10:30:00Z")), 0.0);
  }

  #[test]
  fn a_recovered_run_reattaches_an_active_hold_from_the_reattach_moment() {
    let table = ReservationTable::new(true);
    let reattached = at("2026-12-04T12:00:00Z");
    let _handle = table.reattach_hold(&bucket("ext-2"), "run-recovered", false, reattached);
    assert_eq!(table.reserved_headroom(&bucket("ext-2"), reattached), RESERVED_HEADROOM_PER_RUN);
    assert_eq!(table.reserved_headroom(&bucket("ext-2"), at("2026-12-04T12:30:00Z")), 0.0);
  }

  #[test]
  fn the_switch_off_reads_zero_headroom_for_each_spelling() {
    let now = at("2026-12-04T10:00:00Z");
    for spelling in ["0", "false"] {
      let enabled = parse_herd_reservation(Some(spelling)).unwrap();
      assert!(!enabled, "{spelling} turns the switch off");
      let table = ReservationTable::new(enabled);
      let _handle = table.reserve_promoting(&bucket("ext-1"), "run-a", false, None, now);
      assert_eq!(
        table.reserved_headroom(&bucket("ext-1"), now),
        0.0,
        "{spelling} reads zero reserved headroom"
      );
      assert_eq!(
        table.reserved_count(&bucket("ext-1"), now),
        0,
        "{spelling} reads zero reserved count"
      );
    }
  }

  #[test]
  fn the_switch_defaults_on_and_refuses_a_value_it_does_not_name() {
    assert!(parse_herd_reservation(None).unwrap());
    assert!(parse_herd_reservation(Some("1")).unwrap());
    assert!(parse_herd_reservation(Some(" TRUE ")).unwrap());
    assert!(!parse_herd_reservation(Some("False")).unwrap());
    assert!(
      parse_herd_reservation(Some("no")).is_err(),
      "an unnamed value is refused, not defaulted"
    );
  }

  #[test]
  fn a_run_moved_to_another_bucket_counts_only_on_the_new_one() {
    let table = ReservationTable::new(true);
    let now = at("2026-12-04T10:00:00Z");
    let _first = table.reserve_promoting(&bucket("ext-1"), "run-a", false, None, now);
    let _moved = table.reserve_promoting(&bucket("ext-2"), "run-a", false, None, now);
    assert_eq!(table.reserved_headroom(&bucket("ext-1"), now), 0.0);
    assert_eq!(table.reserved_headroom(&bucket("ext-2"), now), RESERVED_HEADROOM_PER_RUN);
  }

  #[test]
  fn a_pending_hold_counts_until_its_launch_promotes_it_without_double_counting() {
    let table = ReservationTable::new(true);
    let now = at("2026-12-04T10:00:00Z");
    let key = session_hold_key("s1");
    table.upsert_pending(&bucket("ext-1"), key.clone(), now);
    assert_eq!(table.reserved_headroom(&bucket("ext-1"), now), RESERVED_HEADROOM_PER_RUN);
    assert_eq!(table.reserved_count(&bucket("ext-1"), now), 1);
    assert_eq!(
      table.reserved_headroom_excluding(&bucket("ext-1"), Some(key.as_str()), now),
      0.0,
      "the session's own dispatch does not penalize its launch"
    );

    let handle =
      table.reserve_promoting(&bucket("ext-1"), "run-s1", false, Some(key.as_str()), now);
    assert_eq!(
      table.reserved_headroom(&bucket("ext-1"), now),
      RESERVED_HEADROOM_PER_RUN,
      "promotion does not double count"
    );
    drop(handle);
    assert_eq!(
      table.reserved_headroom(&bucket("ext-1"), now),
      0.0,
      "the handle's drop releases the promoted hold"
    );
  }

  #[test]
  fn a_promotion_takes_only_its_exact_key_and_an_absent_key_is_not_an_error() {
    let table = ReservationTable::new(true);
    let now = at("2026-12-04T10:00:00Z");
    table.upsert_pending(&bucket("ext-1"), session_hold_key("s2"), now);
    let _absent = table.reserve_promoting(
      &bucket("ext-1"),
      "run-s1",
      false,
      Some(session_hold_key("s1").as_str()),
      now,
    );
    assert_eq!(
      table.reserved_headroom(&bucket("ext-1"), now),
      RESERVED_HEADROOM_PER_RUN * 2.0,
      "the other session's pending hold stays"
    );

    let _unkeyed = table.reserve_promoting(&bucket("ext-1"), "run-resumed", false, None, now);
    assert_eq!(
      table.reserved_headroom(&bucket("ext-1"), now),
      RESERVED_HEADROOM_PER_RUN * 3.0,
      "an unkeyed promotion takes no pending hold"
    );
  }

  #[test]
  fn a_key_holds_one_bucket_at_a_time() {
    let table = ReservationTable::new(true);
    let now = at("2026-12-04T10:00:00Z");
    table.upsert_pending(&bucket("ext-1"), session_hold_key("s1"), now);
    table.upsert_pending(&bucket("ext-2"), session_hold_key("s1"), now);
    assert_eq!(table.reserved_headroom(&bucket("ext-1"), now), 0.0);
    assert_eq!(table.reserved_headroom(&bucket("ext-2"), now), RESERVED_HEADROOM_PER_RUN);
  }

  #[test]
  fn a_pending_hold_expires_after_sixty_seconds_from_both_reads() {
    let table = ReservationTable::new(true);
    let placed = at("2026-12-04T10:00:00Z");
    table.upsert_pending(&bucket("ext-1"), session_hold_key("s1"), placed);
    let just_before = at("2026-12-04T10:00:59Z");
    assert_eq!(table.reserved_headroom(&bucket("ext-1"), just_before), RESERVED_HEADROOM_PER_RUN);
    let expired = at("2026-12-04T10:01:00Z");
    assert_eq!(table.reserved_headroom(&bucket("ext-1"), expired), 0.0);
    assert_eq!(table.reserved_count(&bucket("ext-1"), expired), 0);
  }

  #[test]
  fn a_switch_off_table_still_writes_and_consumes_pending_holds_but_reads_zero() {
    let table = ReservationTable::new(false);
    let now = at("2026-12-04T10:00:00Z");
    table.upsert_pending(&bucket("ext-1"), session_hold_key("s1"), now);
    assert_eq!(table.holds().pending.len(), 1, "the pending hold is written");
    assert_eq!(table.reserved_headroom(&bucket("ext-1"), now), 0.0);
    let _handle = table.reserve_promoting(
      &bucket("ext-1"),
      "run-s1",
      false,
      Some(session_hold_key("s1").as_str()),
      now,
    );
    assert!(table.holds().pending.is_empty(), "the promotion consumes it");
  }

  #[test]
  fn a_keyed_round_stays_in_use_past_the_hold_time_limit_while_its_handle_lives() {
    let table = ReservationTable::new(true);
    let placed = at("2026-12-04T10:00:00Z");
    let _handle = table.reserve_promoting(&bucket("ext-1"), "round-a", true, None, placed);
    let much_later = at("2026-12-04T12:00:00Z");
    assert_eq!(table.reserved_headroom(&bucket("ext-1"), much_later), 0.0, "the hold expired");
    assert_eq!(table.live_keyed_buckets(), vec![bucket("ext-1")]);
  }

  #[test]
  fn a_keyed_round_leaves_the_set_when_its_handle_drops_and_a_local_run_never_joins_it() {
    let table = ReservationTable::new(false);
    let now = at("2026-12-04T10:00:00Z");
    let _local = table.reserve_promoting(&bucket("ext-2"), "local-run", false, None, now);
    let keyed = table.reserve_promoting(&bucket("ext-1"), "round-a", true, None, now);
    assert_eq!(
      table.live_keyed_buckets(),
      vec![bucket("ext-1")],
      "the switch off does not release a keyed round's login, and a local run is not listed"
    );
    drop(keyed);
    assert!(table.live_keyed_buckets().is_empty(), "the ended round holds no login");
  }
}
