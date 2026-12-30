//! The usage arithmetic of one slot: its headroom, its tier, and the order its logins rank in.
//!
//! Every function here is a pure function of one login's usage reading, the reservation held on that login and the
//! moment it reads at. [`crate::slot_selector`] calls them for each slot and does the filtering and the pool rules.

use charliebot_core::utc_datetime::UtcDateTime;
use charliebot_services::account_usage::{ALL_MODELS, AccountUsageReading, QuotaWindowReading};
use charliebot_services::usage::{
  FIVE_HOUR_WINDOW_MINUTES, NEAR_EXHAUSTION_RESET_HORIZON, WARNING_UTILIZATION,
  WEEKLY_WINDOW_MINUTES,
};
use time::Duration;

/// The remaining share at or below which a login is near full: the warning line's complement, shared with the usage bars.
pub const NEAR_FULL_REMAINING: f64 = 1.0 - WARNING_UTILIZATION;

/// A near-full login whose binding window resets within this span is healthy, because it returns soon. Shared with the
/// usage bars, which turn `imminent_reset` on the same span.
pub const NEAR_FULL_HORIZON: Duration = NEAR_EXHAUSTION_RESET_HORIZON;

/// The score's hours floor, so that a login whose weekly reset is at hand does not divide by zero.
pub const SCORE_HOURS_FLOOR: f64 = 0.5;

/// The score's scale in hours: one week. A login with no future weekly reset counts this many hours away.
pub const SCORE_SCALE_HOURS: f64 = 168.0;

/// Logins whose weekly scores differ by at most this much are tied. The difference is absolute, in the units of
/// [`weekly_score`]: when the weekly reset is a week away the score equals the remaining weekly share, so this is two
/// percentage points of it, and a nearer reset makes the same score gap a smaller share.
pub const SCORE_TIE: f64 = 0.02;

/// A slot's tier. Healthy slots come first, then near-full slots, then overflow slots.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tier {
  /// Below the warning line, or near it with its window about to reset.
  Healthy,
  /// At or past the warning line, with its binding window resetting more than [`NEAR_FULL_HORIZON`] away.
  NearFull,
  /// Its effective remaining share is spent once the reservation is taken, but its raw share is not.
  Overflow,
}

/// A slot's headroom at one moment.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Headroom {
  /// The remaining share of the tightest live window before any reservation. `1.0` for a login with no reading.
  pub raw: f64,
  /// The remaining share after the reservation held on the login.
  pub effective: f64,
  /// The reset of the window that sets `effective`, when that window states one.
  pub binding_reset: Option<UtcDateTime>,
}

impl Headroom {
  /// Whether the slot can take a run at all: its raw share is not spent.
  pub fn is_selectable(&self) -> bool {
    self.raw > 0.0
  }

  /// The slot's tier at `now`.
  pub fn tier(&self, now: UtcDateTime) -> Tier {
    if self.effective <= 0.0 {
      return Tier::Overflow;
    }
    let near_full = self.effective <= NEAR_FULL_REMAINING
      && self
        .binding_reset
        .is_some_and(|reset| reset.into_inner() - now.into_inner() > NEAR_FULL_HORIZON);
    if near_full { Tier::NearFull } else { Tier::Healthy }
  }
}

/// The headroom of a reading, with `reserved` taken off its five-hour window.
///
/// The herd reservation falls on the five-hour window. A login with no live five-hour window (no reading, no window, or
/// only a weekly one) takes the reservation against an implicit full five-hour window: a login that has just reset
/// still holds its concurrent runs back. Its raw share is untouched, so the login stays selectable until the reservation
/// spends it.
pub fn headroom(reading: Option<&AccountUsageReading>, reserved: f64) -> Headroom {
  let windows = reading.map_or(&[][..], |reading| reading.windows.as_slice());
  let mut raw = f64::INFINITY;
  let mut effective = f64::INFINITY;
  let mut binding_reset = None;
  let mut five_hour_live = false;
  for window in windows {
    let remaining = 1.0 - window.utilization;
    raw = raw.min(remaining);
    let five_hour = window.window_minutes.map(u64::from) == Some(FIVE_HOUR_WINDOW_MINUTES);
    five_hour_live |= five_hour;
    let held = if five_hour { reserved } else { 0.0 };
    let after = remaining - held;
    if after < effective {
      effective = after;
      binding_reset = window.resets_at;
    }
  }
  if windows.is_empty() {
    raw = 1.0;
    effective = 1.0;
  }
  if !five_hour_live && reserved > 0.0 {
    let after_5h = (1.0 - reserved).max(0.0);
    if after_5h < effective {
      effective = after_5h;
      binding_reset = None;
    }
  }
  Headroom { raw, effective, binding_reset }
}

/// Whether a reading has measured its login: at least one window is stated. A login that no poll or streamed event has
/// read keeps full headroom by default, and that headroom is not a measurement.
pub fn measured(reading: Option<&AccountUsageReading>) -> bool {
  reading.is_some_and(|reading| !reading.windows.is_empty())
}

/// The login's weekly window: the account-wide one when the reading has it, else any weekly one.
fn weekly_window(reading: &AccountUsageReading) -> Option<&QuotaWindowReading> {
  let weekly = |window: &&QuotaWindowReading| {
    window.window_minutes.map(i64::from) == Some(WEEKLY_WINDOW_MINUTES)
  };
  reading
    .windows
    .iter()
    .find(|window| weekly(window) && window.scope == ALL_MODELS)
    .or_else(|| reading.windows.iter().find(weekly))
}

/// A login's weight on the weekly window: its remaining weekly share. A login with no weekly window weighs its effective
/// headroom.
pub fn weekly_weight(reading: Option<&AccountUsageReading>, effective: f64) -> f64 {
  match reading.and_then(weekly_window) {
    Some(window) => 1.0 - window.utilization,
    None => effective,
  }
}

/// The hours from `now` to the login's weekly reset, floored at [`SCORE_HOURS_FLOOR`]. A week when the weekly reset is
/// absent or has passed.
pub fn weekly_hours(reading: Option<&AccountUsageReading>, now: UtcDateTime) -> f64 {
  match reading.and_then(weekly_window).and_then(|window| window.resets_at) {
    Some(reset) if reset > now => {
      ((reset.into_inner() - now.into_inner()).as_seconds_f64() / 3600.0).max(SCORE_HOURS_FLOOR)
    }
    Some(_) | None => SCORE_SCALE_HOURS,
  }
}

/// The share of a login's weekly window that its score counts. With a weekly window it is the remaining weekly share,
/// discounted multiplicatively by the reservation held on the login, so a login that is nearly spent this week keeps a
/// score when it has a little left. Without one it is the effective headroom, which already carries the reservation.
pub fn weekly_share(reading: Option<&AccountUsageReading>, effective: f64, reserved: f64) -> f64 {
  match reading.and_then(weekly_window) {
    Some(window) => (1.0 - window.utilization) * (1.0 - reserved).max(0.0),
    None => effective.max(0.0),
  }
}

/// A login's weekly score: its [`weekly_share`] times a week of hours over its [`weekly_hours`].
pub fn weekly_score(
  reading: Option<&AccountUsageReading>,
  effective: f64,
  reserved: f64,
  now: UtcDateTime,
) -> f64 {
  weekly_share(reading, effective, reserved) * SCORE_SCALE_HOURS / weekly_hours(reading, now)
}

/// One login in a same-option ranking.
#[derive(Clone, Debug, PartialEq)]
pub struct Contender {
  /// The login's place in the order its option lists its logins.
  pub index: usize,
  /// The login's weight: its weekly remaining share, the value the score is built on.
  pub weight: f64,
  /// The login's [`weekly_score`].
  pub score: f64,
  /// When the login last produced a usage event. The least recently read login wins a tie of weight.
  pub read_at: Option<UtcDateTime>,
}

/// The index of the login a same-option ranking picks. Every login whose score is within [`SCORE_TIE`] of the best, in
/// absolute score, is tied. The tie goes to the most weight, then to the least recently read login, then to the earliest
/// in order. `None` for an empty ranking.
pub fn rank(contenders: &[Contender]) -> Option<usize> {
  let best = contenders.iter().map(|contender| contender.score).reduce(f64::max)?;
  let read_key = |contender: &Contender| {
    contender.read_at.map_or(i128::MIN, |read_at| read_at.into_inner().unix_timestamp_nanos())
  };
  contenders
    .iter()
    .filter(|contender| best - contender.score <= SCORE_TIE)
    .min_by(|left, right| {
      right.weight.total_cmp(&left.weight).then(read_key(left).cmp(&read_key(right)))
    })
    .map(|contender| contender.index)
}

#[cfg(test)]
mod tests {
  use super::*;

  fn at(text: &str) -> UtcDateTime {
    UtcDateTime::parse(text).unwrap()
  }

  fn window(
    utilization: f64,
    minutes: Option<u32>,
    resets_at: Option<&str>,
    scope: &str,
  ) -> QuotaWindowReading {
    QuotaWindowReading {
      utilization,
      resets_at: resets_at.map(at),
      window_minutes: minutes,
      scope: scope.to_string(),
    }
  }

  fn reading(windows: Vec<QuotaWindowReading>) -> AccountUsageReading {
    AccountUsageReading {
      sampled_at: Some(at("2026-12-04T10:00:00Z")),
      windows,
      last_event_at: None,
      credentials_present: true,
      token_ttl_seconds: None,
    }
  }

  const NOW: &str = "2026-12-04T10:00:00Z";

  #[test]
  fn an_absent_reading_takes_the_reservation_against_an_implicit_five_hour_window() {
    let held = headroom(None, 0.05);
    assert_eq!(held.raw, 1.0, "the raw share is untouched, so the login stays selectable");
    assert!((held.effective - 0.95).abs() < 1e-12);
    assert_eq!(held.tier(at(NOW)), Tier::Healthy);
    let spent = headroom(None, 1.0);
    assert!(spent.is_selectable());
    assert_eq!(
      spent.tier(at(NOW)),
      Tier::Overflow,
      "a reservation that takes the whole implicit window overflows"
    );
  }

  #[test]
  fn a_weekly_only_reading_takes_the_reservation_against_an_implicit_five_hour_window() {
    let weekly_only = reading(vec![window(0.10, Some(10_080), None, "*")]);
    assert!(
      (headroom(Some(&weekly_only), 0.05).effective - 0.90).abs() < 1e-12,
      "the weekly share is the tighter"
    );
    let full_reservation = reading(vec![window(0.10, Some(10_080), None, "*")]);
    assert_eq!(headroom(Some(&full_reservation), 1.0).tier(at(NOW)), Tier::Overflow);
  }

  #[test]
  fn a_live_five_hour_window_takes_the_reservation_and_no_implicit_one_is_added() {
    let reading = reading(vec![window(0.50, Some(300), Some("2026-12-04T12:00:00Z"), "*")]);
    assert!((headroom(Some(&reading), 0.05).effective - 0.45).abs() < 1e-12);
  }

  #[test]
  fn the_reservation_falls_on_the_five_hour_window_and_not_the_weekly_window() {
    let reading = reading(vec![
      window(0.50, Some(300), Some("2026-12-04T12:00:00Z"), "*"),
      window(0.20, Some(10_080), Some("2026-12-10T00:00:00Z"), "*"),
    ]);
    let headroom = headroom(Some(&reading), 0.05);
    assert!((headroom.raw - 0.50).abs() < 1e-12, "the tightest window is the five-hour one");
    assert!(
      (headroom.effective - 0.45).abs() < 1e-12,
      "the five-hour window alone gives up the reservation"
    );
    let weekly_only = self::reading(vec![window(0.80, Some(10_080), None, "*")]);
    assert!((self::headroom(Some(&weekly_only), 0.05).effective - 0.20).abs() < 1e-12);
  }

  #[test]
  fn zero_reservation_leaves_the_headroom_at_the_raw_share() {
    let reading = reading(vec![window(0.90, Some(300), Some("2026-12-04T12:00:00Z"), "*")]);
    let headroom = headroom(Some(&reading), 0.0);
    assert!((headroom.effective - headroom.raw).abs() < 1e-12);
  }

  #[test]
  fn a_spent_window_is_not_selectable_and_a_reservation_past_the_share_is_overflow() {
    let spent = reading(vec![window(1.0, Some(300), Some("2026-12-04T12:00:00Z"), "*")]);
    assert!(!headroom(Some(&spent), 0.0).is_selectable());

    let overflowing = reading(vec![window(0.97, Some(300), Some("2026-12-04T12:00:00Z"), "*")]);
    let headroom = headroom(Some(&overflowing), 0.05);
    assert!(headroom.is_selectable(), "the raw share is 0.03");
    assert_eq!(
      headroom.tier(at(NOW)),
      Tier::Overflow,
      "the reservation takes the effective share below zero"
    );
  }

  #[test]
  fn a_login_past_the_line_with_a_reset_beyond_forty_five_minutes_is_near_full() {
    let reading = reading(vec![window(0.93, Some(300), Some("2026-12-04T12:00:00Z"), "*")]);
    assert_eq!(headroom(Some(&reading), 0.0).tier(at(NOW)), Tier::NearFull);
  }

  #[test]
  fn a_reset_within_forty_five_minutes_keeps_a_login_healthy_and_a_missing_reset_never_makes_it_near_full()
   {
    let soon = reading(vec![window(0.93, Some(300), Some("2026-12-04T10:30:00Z"), "*")]);
    assert_eq!(
      headroom(Some(&soon), 0.0).tier(at(NOW)),
      Tier::Healthy,
      "44 minutes is inside the horizon"
    );
    let just_outside = reading(vec![window(0.93, Some(300), Some("2026-12-04T10:46:00Z"), "*")]);
    assert_eq!(
      headroom(Some(&just_outside), 0.0).tier(at(NOW)),
      Tier::NearFull,
      "46 minutes is outside it"
    );
    let no_reset = reading(vec![window(0.95, Some(300), None, "*")]);
    assert_eq!(
      headroom(Some(&no_reset), 0.0).tier(at(NOW)),
      Tier::Healthy,
      "a missing reset is never near full"
    );
  }

  #[test]
  fn the_weekly_score_is_the_weekly_weight_over_the_hours_to_the_weekly_reset() {
    let reading = reading(vec![window(0.40, Some(10_080), Some("2026-12-05T10:00:00Z"), "*")]);
    // 0.60 weight, 24 hours to the weekly reset: 0.60 * 168 / 24.
    assert!((weekly_score(Some(&reading), 0.6, 0.0, at(NOW)) - 4.2).abs() < 1e-9);
  }

  #[test]
  fn the_weekly_score_floors_the_hours_and_counts_a_week_when_the_reset_is_absent_or_past() {
    let near = reading(vec![window(0.0, Some(10_080), Some("2026-12-04T10:10:00Z"), "*")]);
    assert!(
      (weekly_score(Some(&near), 1.0, 0.0, at(NOW)) - 336.0).abs() < 1e-9,
      "ten minutes floors to half an hour"
    );
    let absent = reading(vec![window(0.0, Some(10_080), None, "*")]);
    assert!((weekly_score(Some(&absent), 1.0, 0.0, at(NOW)) - 1.0).abs() < 1e-9);
    assert!(
      (weekly_score(None, 0.75, 0.0, at(NOW)) - 0.75).abs() < 1e-9,
      "no reading scores the effective headroom"
    );
  }

  #[test]
  fn the_weekly_score_reads_the_account_wide_weekly_window_not_a_family_window() {
    let reading = reading(vec![
      window(0.90, Some(10_080), Some("2026-12-05T10:00:00Z"), "opus"),
      window(0.20, Some(10_080), Some("2026-12-05T10:00:00Z"), "*"),
    ]);
    assert!((weekly_score(Some(&reading), 0.1, 0.0, at(NOW)) - 0.80 * 168.0 / 24.0).abs() < 1e-9);
  }

  #[test]
  fn the_weekly_score_discounts_the_weekly_share_multiplicatively_and_never_zeroes_a_small_remainder()
   {
    // 85% weekly used, 2 hours to the reset: the base score is 0.15 * 168 / 2 = 12.6. Three runs hold 0.15 of the
    // five-hour window, which discounts the share to 0.15 * 0.85 rather than subtracting it from the 0.15 remainder.
    let urgent = reading(vec![window(0.85, Some(10_080), Some("2026-12-04T12:00:00Z"), "*")]);
    assert!((weekly_score(Some(&urgent), 0.0, 0.0, at(NOW)) - 12.6).abs() < 1e-9);
    assert!(
      (weekly_score(Some(&urgent), 0.0, 0.15, at(NOW)) - 0.15 * 0.85 * 168.0 / 2.0).abs() < 1e-9
    );
    assert!(
      weekly_score(Some(&urgent), 0.0, 0.15, at(NOW)) > 10.0,
      "the urgent login keeps a score"
    );
  }

  #[test]
  fn a_login_without_a_weekly_window_scores_its_effective_headroom_without_a_second_discount() {
    let five_hour_only = reading(vec![window(0.20, Some(300), Some("2026-12-04T12:00:00Z"), "*")]);
    // The effective headroom already carries the reservation: 0.80 - 0.05 = 0.75, scored once.
    let effective = headroom(Some(&five_hour_only), 0.05).effective;
    assert!((weekly_score(Some(&five_hour_only), effective, 0.05, at(NOW)) - 0.75).abs() < 1e-9);
  }

  fn contender(index: usize, weight: f64, score: f64, read_at: Option<&str>) -> Contender {
    Contender { index, weight, score, read_at: read_at.map(at) }
  }

  #[test]
  fn the_most_score_wins_outside_the_tie_band() {
    let picked = rank(&[contender(0, 0.5, 1.0, None), contender(1, 0.9, 2.0, None)]);
    assert_eq!(picked, Some(1));
  }

  #[test]
  fn a_higher_score_wins_even_with_a_lower_weight_when_the_gap_is_beyond_the_tie_band() {
    // The scores differ by 1.0, far beyond the absolute band of 0.02, so the higher score wins although its weight is lower.
    let picked = rank(&[contender(0, 0.2, 2.0, None), contender(1, 0.9, 1.0, None)]);
    assert_eq!(picked, Some(0));
  }

  #[test]
  fn the_tie_band_is_an_absolute_score_difference_of_two_hundredths() {
    // 0.015 apart is tied, so the heavier weight wins. 0.025 apart is not, so the higher score wins.
    let tied = rank(&[contender(0, 0.5, 1.0, None), contender(1, 0.6, 0.985, None)]);
    assert_eq!(tied, Some(1));
    let apart = rank(&[contender(0, 0.5, 1.0, None), contender(1, 0.6, 0.975, None)]);
    assert_eq!(apart, Some(0));
  }

  #[test]
  fn inside_the_tie_band_the_most_weight_wins_then_the_least_recently_read_then_the_order() {
    // The two scores differ by 0.001, inside the absolute band of 0.02: tied. The heavier weight wins.
    let heavier = rank(&[contender(0, 0.5, 1.0, None), contender(1, 0.6, 0.999, None)]);
    assert_eq!(heavier, Some(1));
    // Equal weights: the login read longest ago wins.
    let stale = rank(&[
      contender(0, 0.5, 1.0, Some("2026-12-04T09:59:00Z")),
      contender(1, 0.5, 1.0, Some("2026-12-04T09:00:00Z")),
    ]);
    assert_eq!(stale, Some(1));
    // Equal weights and reads: the earlier login in order wins.
    let order = rank(&[contender(0, 0.5, 1.0, None), contender(1, 0.5, 1.0, None)]);
    assert_eq!(order, Some(0));
  }

  #[test]
  fn an_empty_ranking_picks_nothing() {
    assert_eq!(rank(&[]), None);
  }
}
