//! One live queue ref and the heartbeat commit it points at.

/// One live ref of the queue with the heartbeat it points at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Beat {
  pub refname: String,
  pub sha: String,
  pub parent: String,
  pub beat_at: i64,
  pub holder: String,
}

impl Beat {
  pub(crate) fn age(&self, now: i64) -> i64 {
    now - self.beat_at
  }
}
