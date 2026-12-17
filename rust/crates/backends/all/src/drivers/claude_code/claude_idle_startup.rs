//! When a Claude master session's idle timer is armed, judged from its last request time. A finished round and a server
//! restart both arm through this path, so a restart arms the timer the round would have armed.

use charliebot_services::backend::IdleArmContext;
use charliebot_store::metadata::UtcDateTime;
use futures_util::future::BoxFuture;
use time::Duration;

use super::{claude_compaction, claude_idle_compaction};

/// What the idle timer does for a session whose last request is `elapsed` old.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartupIdle {
  /// The idle delay has not passed: the timer fires after the remaining delay.
  ArmRemaining(Duration),
  /// The idle delay has passed and the cache is still warm: the timer fires now.
  CompactNow,
  /// The cache has expired: no timer is armed and no compaction runs.
  Expired,
}

fn idle_delay() -> Duration {
  Duration::seconds(claude_idle_compaction::IDLE_DELAY.as_secs() as i64)
}

fn cache_window() -> Duration {
  Duration::seconds(claude_compaction::CACHE_TTL.as_secs() as i64)
}

/// Classifies a session by the time since its last request.
pub fn classify(elapsed: Duration) -> StartupIdle {
  if elapsed >= cache_window() {
    StartupIdle::Expired
  } else if elapsed < idle_delay() {
    StartupIdle::ArmRemaining(idle_delay() - elapsed)
  } else {
    StartupIdle::CompactNow
  }
}

/// Arms the session's idle timer from its stored last request time, unless that request's cache has expired. The
/// compaction gate (`should_compact`) runs again when the timer fires.
pub fn arm_within_cache_window(ctx: IdleArmContext<'_>) -> BoxFuture<'_, anyhow::Result<()>> {
  Box::pin(async move {
    let metadata = ctx.features.store.read_metadata_fresh(ctx.session_id)?.ok_or_else(|| {
      anyhow::anyhow!("session {} disappeared before idle compaction was armed", ctx.session_id)
    })?;
    let (_, last_request_at) = (ctx.context_state)(&metadata)?;
    if let Some(last_request_at) = last_request_at {
      let elapsed = UtcDateTime::now().into_inner() - last_request_at.into_inner();
      if classify(elapsed) == StartupIdle::Expired {
        return Ok(());
      }
    }
    claude_idle_compaction::arm_for_round(ctx).await
  })
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn an_elapsed_time_under_the_idle_delay_arms_the_remaining_delay() {
    assert_eq!(
      classify(time::Duration::ZERO),
      StartupIdle::ArmRemaining(time::Duration::minutes(54))
    );
    assert_eq!(
      classify(time::Duration::minutes(53) + time::Duration::seconds(59)),
      StartupIdle::ArmRemaining(time::Duration::seconds(1))
    );
  }

  #[test]
  fn an_elapsed_time_from_the_idle_delay_to_the_cache_window_compacts_now() {
    assert_eq!(classify(time::Duration::minutes(54)), StartupIdle::CompactNow);
    assert_eq!(
      classify(time::Duration::minutes(59) + time::Duration::seconds(59)),
      StartupIdle::CompactNow
    );
  }

  #[test]
  fn an_elapsed_time_from_the_cache_window_on_is_expired() {
    assert_eq!(classify(time::Duration::minutes(60)), StartupIdle::Expired);
    assert_eq!(classify(time::Duration::hours(2)), StartupIdle::Expired);
  }
}
