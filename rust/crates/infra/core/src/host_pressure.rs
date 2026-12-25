//! The host's accumulated pressure stalls, to tell how long a section ran on a contended host.

use std::time::Duration;

/// The time in which at least one task was stalled on each resource, since boot. None where the kernel has no
/// pressure accounting.
#[derive(Clone, Copy, Debug)]
pub struct HostStall {
  pub cpu: Option<Duration>,
  pub io: Option<Duration>,
  pub memory: Option<Duration>,
}

impl HostStall {
  pub fn now() -> Self {
    Self {
      cpu: some_total("/proc/pressure/cpu"),
      io: some_total("/proc/pressure/io"),
      memory: some_total("/proc/pressure/memory"),
    }
  }

  /// The stall time added since `earlier`.
  pub fn since(&self, earlier: &Self) -> Self {
    let delta = |now: Option<Duration>, then: Option<Duration>| Some(now?.saturating_sub(then?));
    Self {
      cpu: delta(self.cpu, earlier.cpu),
      io: delta(self.io, earlier.io),
      memory: delta(self.memory, earlier.memory),
    }
  }
}

/// The `total=` microseconds of a pressure file's `some` line.
fn some_total(path: &str) -> Option<Duration> {
  let text = std::fs::read_to_string(path).ok()?;
  let some = text.lines().find(|line| line.starts_with("some "))?;
  let total = some.split_whitespace().find_map(|word| word.strip_prefix("total="))?;
  total.parse().ok().map(Duration::from_micros)
}
