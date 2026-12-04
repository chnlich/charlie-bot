//! The foreground guard start alert. `foreground-call` reports each guard unit that does not start to
//! `POST /api/internal/foreground-guard-start-failure`. A streak of such reports sends the host owner one Slack DM and
//! writes one server log line. A report more than `STREAK_GAP` after the one before it starts a new streak.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::Request;
use axum::response::Response;
use charliebot_compat::request_body::{self, BodyModel, Field, FieldType, text_field};
use charliebot_compat::responses;
use charliebot_compat::routing::post_only;
use charliebot_registry::FeatureContext;
use http::StatusCode;
use serde_json::{Value, json};

/// The route that `foreground-call` reports a guard unit's start failure to. The router and the CLI both use it.
pub const GUARD_START_FAILURE_PATH: &str = "/api/internal/foreground-guard-start-failure";

/// The failures in one streak that open its alert. The DM and the log line go out once, on this failure.
const ALERT_AFTER_FAILURES: u32 = 3;

/// The longest gap between two failures of one streak.
const STREAK_GAP: Duration = Duration::from_secs(10 * 60);

/// The longest error text one report carries, in characters.
const MAX_ERROR_CHARS: usize = 2000;

const ERROR_FIELD: &str = "error";
const REPORT_FIELDS: &[Field] = &[Field::required(ERROR_FIELD, FieldType::String).max_length(MAX_ERROR_CHARS)];
const REPORT_BODY: BodyModel = BodyModel::required(REPORT_FIELDS).forbid_extra();

/// One streak: when its last failure came, how many failures it holds and whether its alert has gone out.
#[derive(Clone, Copy)]
struct Streak {
  last: Instant,
  failures: u32,
  alerted: bool,
}

/// The open streak of guard start failures. Each `record` takes the failure's time, so the streak's boundaries are
/// tested without a clock.
#[derive(Default)]
struct GuardStartStreak {
  open: Mutex<Option<Streak>>,
}

impl GuardStartStreak {
  /// Count one failure at `now`. Returns the streak's failure count when this failure opens its alert, which happens
  /// once per streak.
  fn record(&self, now: Instant) -> Option<u32> {
    let mut open = self.open.lock().expect("the guard start streak is never poisoned");
    let mut streak = match *open {
      Some(streak) if now.saturating_duration_since(streak.last) <= STREAK_GAP => streak,
      _ => Streak { last: now, failures: 0, alerted: false },
    };
    streak.last = now;
    streak.failures += 1;
    let alert = (!streak.alerted && streak.failures >= ALERT_AFTER_FAILURES).then_some(streak.failures);
    streak.alerted |= alert.is_some();
    *open = Some(streak);
    alert
  }
}

/// The route's state: the features that send the owner DM, and the streak the reports advance.
struct GuardStartRoute {
  features: Arc<FeatureContext>,
  streak: GuardStartStreak,
}

impl GuardStartRoute {
  /// The server log line and the owner DM of one streak's alert. A DM that does not send is logged as an error, so the
  /// log line is then the record.
  async fn alert(&self, failures: u32, error: &str) {
    tracing::warn!(failures, error, "foreground_guard_start_alert");
    let text = alert_text(failures, error);
    let sent = match self.features.registry.owner_dm_sender() {
      Ok(send) => send(&self.features, &text).await,
      Err(error) => Err(error),
    };
    match sent {
      Ok(ts) => tracing::info!(ts = %ts, "foreground_guard_start_dm_sent"),
      Err(error) => tracing::error!(error = %error, "foreground_guard_start_dm_failed"),
    }
  }
}

fn alert_text(failures: u32, error: &str) -> String {
  format!(
    "CharlieBot foreground guard units failed to start {failures} times in a row. Agent shell commands do not run \
     until a guard unit starts again.\nLast error: {error}"
  )
}

/// The guard start failure route under the internal API path.
pub fn routes(features: &Arc<FeatureContext>) -> Router {
  let state = Arc::new(GuardStartRoute { features: Arc::clone(features), streak: GuardStartStreak::default() });
  Router::new().route(GUARD_START_FAILURE_PATH, post_only(post_failure)).with_state(state)
}

/// Whether a path is the guard start failure route, whatever the method.
pub fn matches(path: &str) -> bool {
  path == GUARD_START_FAILURE_PATH
}

/// `POST /api/internal/foreground-guard-start-failure`: count one reported failure. When the failure opens a streak's
/// alert and `enable_foreground_guard_alert` is on, write the log line and DM the host owner. Answers `{"ok": true}`
/// either way.
async fn post_failure(State(route): State<Arc<GuardStartRoute>>, request: Request<Body>) -> Response {
  let (parts, stream) = request.into_parts();
  let body = match request_body::read(&parts.headers, stream).await {
    Ok(body) => body,
    Err(response) => return *response,
  };
  let fields = match body.validate(&REPORT_BODY) {
    Ok(Some(Value::Object(fields))) => fields,
    Ok(_) => unreachable!("a required model validates a body to its fields"),
    Err(response) => return *response,
  };
  let enabled = match route.features.config.get() {
    Ok(cfg) => cfg.server.enable_foreground_guard_alert,
    Err(error) => return responses::internal_error("RuntimeError", error.to_string()),
  };
  if enabled && let Some(failures) = route.streak.record(Instant::now()) {
    route.alert(failures, &text_field(&fields, ERROR_FIELD)).await;
  }
  responses::json(StatusCode::OK, &json!({"ok": true}))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_single_transient_failure_opens_no_alert() {
    let streak = GuardStartStreak::default();
    assert_eq!(streak.record(Instant::now()), None);
  }

  #[test]
  fn the_third_failure_of_a_streak_opens_its_one_alert() {
    let streak = GuardStartStreak::default();
    let start = Instant::now();
    let alerts: Vec<Option<u32>> = (0..5).map(|step| streak.record(start + Duration::from_secs(step))).collect();
    assert_eq!(alerts, [None, None, Some(ALERT_AFTER_FAILURES), None, None]);
  }

  #[test]
  fn a_failure_after_the_streak_gap_starts_a_new_streak_with_its_own_alert() {
    let streak = GuardStartStreak::default();
    let start = Instant::now();
    for step in 0..ALERT_AFTER_FAILURES {
      streak.record(start + Duration::from_secs(step.into()));
    }
    let last = start + Duration::from_secs((ALERT_AFTER_FAILURES - 1).into());
    let next = last + STREAK_GAP + Duration::from_secs(1);
    let alerts: Vec<Option<u32>> = (0..3).map(|step| streak.record(next + Duration::from_secs(step))).collect();
    assert_eq!(alerts, [None, None, Some(ALERT_AFTER_FAILURES)]);
  }
}
