//! The reservation table: the headroom that each live run holds on its quota bucket while the run is alive.
//!
//! A run that starts on a bucket holds a [`ReservationHandle`]. The table keeps a weak reference to the handle. A hold
//! counts while its handle lives and its placement is younger than [`RESERVATION_HOLD`]. Dropping the handle when the
//! run ends releases the hold at once, and a hold past its time limit stops counting even while its handle lives.
//!
//! The table stays in memory. A reservation belongs to a running process: a restart drops the table, and a recovered
//! run takes its hold back with [`ReservationTable::reattach_hold`].
//!
//! The switch `ENABLE_HERD_RESERVATION` (read by [`herd_reservation_enabled`]) controls only the headroom that the
//! table reports. With the switch off the table still tracks each run, and [`ReservationTable::reserved_headroom`] reads
//! `0.0`, so the selection reads the same structure either way.

use std::sync::{Arc, Mutex, Weak};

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

/// Read the herd reservation switch from the environment. A value that is not one of the four spellings is an error,
/// so a typo does not leave the switch at its default.
pub fn herd_reservation_enabled() -> anyhow::Result<bool> {
  match std::env::var(ENABLE_HERD_RESERVATION) {
    Ok(value) => parse_herd_reservation(Some(&value)),
    Err(std::env::VarError::NotPresent) => Ok(true),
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

/// One run's hold on one bucket. Dropping the handle releases the hold.
#[derive(Debug)]
pub struct ReservationHandle {
  bucket: QuotaBucketKey,
  run_id: String,
  placed_at: UtcDateTime,
}

/// The live holds of every run, on every bucket.
#[derive(Debug)]
pub struct ReservationTable {
  /// Whether the headroom counts: the value of [`herd_reservation_enabled`] at startup.
  enabled: bool,
  holds: Mutex<Vec<Weak<ReservationHandle>>>,
}

impl ReservationTable {
  /// An empty table whose headroom counts when `enabled` is set.
  pub fn new(enabled: bool) -> Self {
    Self { enabled, holds: Mutex::new(Vec::new()) }
  }

  /// Hold `bucket` for `run_id` from `now`, and return the run's handle. A run's earlier hold is released, because a run
  /// counts only on the bucket it runs on now.
  pub fn reserve(&self, bucket: &QuotaBucketKey, run_id: &str, now: UtcDateTime) -> Arc<ReservationHandle> {
    let mut holds = self.holds.lock().expect("the reservation table is not poisoned");
    holds.retain(|weak| weak.upgrade().is_none_or(|handle| handle.run_id != run_id));
    let handle = Arc::new(ReservationHandle { bucket: bucket.clone(), run_id: run_id.to_string(), placed_at: now });
    holds.push(Arc::downgrade(&handle));
    handle
  }

  /// Take back the hold of a run that a restart recovered. The hold counts from `now`, the moment it is reattached.
  pub fn reattach_hold(&self, bucket: &QuotaBucketKey, run_id: &str, now: UtcDateTime) -> Arc<ReservationHandle> {
    self.reserve(bucket, run_id, now)
  }

  /// The headroom that the live holds on `bucket` take at `now`: [`RESERVED_HEADROOM_PER_RUN`] per hold. The result is
  /// `0.0` when the switch is off.
  pub fn reserved_headroom(&self, bucket: &QuotaBucketKey, now: UtcDateTime) -> f64 {
    if !self.enabled {
      return 0.0;
    }
    let mut holds = self.holds.lock().expect("the reservation table is not poisoned");
    holds.retain(|weak| {
      weak.upgrade().is_some_and(|handle| now.into_inner() - handle.placed_at.into_inner() < RESERVATION_HOLD)
    });
    let live = holds.iter().filter_map(Weak::upgrade).filter(|handle| &handle.bucket == bucket).count();
    RESERVED_HEADROOM_PER_RUN * live as f64
  }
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
    let handle = table.reserve(&bucket("ext-1"), "run-a", now);
    assert_eq!(table.reserved_headroom(&bucket("ext-1"), now), RESERVED_HEADROOM_PER_RUN);
    drop(handle);
    assert_eq!(table.reserved_headroom(&bucket("ext-1"), now), 0.0, "the RAII drop releases the hold");
  }

  #[test]
  fn a_hold_expires_thirty_minutes_after_its_placement_even_while_its_handle_lives() {
    let table = ReservationTable::new(true);
    let placed = at("2026-12-04T10:00:00Z");
    let _handle = table.reserve(&bucket("ext-1"), "run-a", placed);
    assert_eq!(table.reserved_headroom(&bucket("ext-1"), at("2026-12-04T10:29:59Z")), RESERVED_HEADROOM_PER_RUN);
    assert_eq!(table.reserved_headroom(&bucket("ext-1"), at("2026-12-04T10:30:00Z")), 0.0);
  }

  #[test]
  fn a_recovered_run_reattaches_an_active_hold_from_the_reattach_moment() {
    let table = ReservationTable::new(true);
    let reattached = at("2026-12-04T12:00:00Z");
    let _handle = table.reattach_hold(&bucket("ext-2"), "run-recovered", reattached);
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
      let _handle = table.reserve(&bucket("ext-1"), "run-a", now);
      assert_eq!(table.reserved_headroom(&bucket("ext-1"), now), 0.0, "{spelling} reads zero reserved headroom");
    }
  }

  #[test]
  fn the_switch_defaults_on_and_refuses_a_value_it_does_not_name() {
    assert!(parse_herd_reservation(None).unwrap());
    assert!(parse_herd_reservation(Some("1")).unwrap());
    assert!(parse_herd_reservation(Some(" TRUE ")).unwrap());
    assert!(!parse_herd_reservation(Some("False")).unwrap());
    assert!(parse_herd_reservation(Some("no")).is_err(), "an unnamed value is refused, not defaulted");
  }

  #[test]
  fn a_run_moved_to_another_bucket_counts_only_on_the_new_one() {
    let table = ReservationTable::new(true);
    let now = at("2026-12-04T10:00:00Z");
    let _first = table.reserve(&bucket("ext-1"), "run-a", now);
    let _moved = table.reserve(&bucket("ext-2"), "run-a", now);
    assert_eq!(table.reserved_headroom(&bucket("ext-1"), now), 0.0);
    assert_eq!(table.reserved_headroom(&bucket("ext-2"), now), RESERVED_HEADROOM_PER_RUN);
  }
}
