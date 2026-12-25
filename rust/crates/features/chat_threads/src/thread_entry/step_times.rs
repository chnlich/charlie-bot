//! The time of each step of a reply's checks, for the posted line's `steps_ms` field.

use std::fmt::Write as _;
use std::time::Instant;

pub(crate) struct StepTimes {
  last: Instant,
  steps: String,
}

impl StepTimes {
  pub(crate) fn start() -> Self {
    Self { last: Instant::now(), steps: String::new() }
  }

  /// Close the step that began at the previous mark (or at the start) under `name`.
  pub(crate) fn mark(&mut self, name: &str) {
    let now = Instant::now();
    let separator = if self.steps.is_empty() { "" } else { " " };
    let _ = write!(self.steps, "{separator}{name}={}", now.duration_since(self.last).as_millis());
    self.last = now;
  }

  /// The closed steps as `name=milliseconds` pairs, in order.
  pub(crate) fn line(&self) -> &str {
    &self.steps
  }
}
