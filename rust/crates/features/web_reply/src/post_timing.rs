//! The phase times of one web reply post. A post writes one `web_reply_post_phases` log line when its timer drops. A
//! caller that disconnects drops the post's future mid-phase, so the line is written from `Drop` as well, with the
//! outcome `dropped`. The phase that was running then is the one after `last_lap`.

use std::time::Instant;

use serde_json::Value;

use crate::reply_shared::WebReplyError;

/// The laps of one post, in order. Each lap is the milliseconds since the previous lap.
pub struct PostTiming {
  session_id: String,
  started: Instant,
  last: Instant,
  laps: Vec<(&'static str, f64)>,
  outcome: Option<&'static str>,
}

impl PostTiming {
  pub fn start(session_id: &str) -> Self {
    let now = Instant::now();
    Self {
      session_id: session_id.to_string(),
      started: now,
      last: now,
      laps: Vec::new(),
      outcome: None,
    }
  }

  /// Records the time since the previous lap under `name`.
  pub fn lap(&mut self, name: &'static str) {
    let now = Instant::now();
    self.laps.push((name, now.duration_since(self.last).as_secs_f64() * 1000.0));
    self.last = now;
  }

  /// Sets the outcome of a post that answers with the reply stored by an earlier submission.
  pub fn replayed(&mut self) {
    self.outcome = Some("replayed");
  }

  /// Sets the outcome from the post's result, unless the post already set one.
  pub fn finish(&mut self, result: &Result<Value, WebReplyError>) {
    self.outcome.get_or_insert(match result {
      Ok(_) => "posted",
      Err(WebReplyError::Refused { .. }) => "refused",
      Err(WebReplyError::Failed(_)) => "failed",
    });
  }
}

impl Drop for PostTiming {
  fn drop(&mut self) {
    let laps =
      self.laps.iter().map(|(name, ms)| format!("{name}={ms:.1}")).collect::<Vec<_>>().join(" ");
    let last_lap = self.laps.last().map_or("none", |(name, _)| name);
    let total_ms = self.started.elapsed().as_secs_f64() * 1000.0;
    tracing::info!(
      session = %self.session_id,
      outcome = self.outcome.unwrap_or("dropped"),
      total_ms = format!("{total_ms:.1}"),
      last_lap,
      laps,
      "web_reply_post_phases"
    );
  }
}
