//! The host's pressure stalls, to tell how contended the host was. This module is the one reader of the kernel's
//! pressure files.

use std::time::Duration;

/// A resource whose stalls the kernel accounts.
#[derive(Clone, Copy, Debug)]
pub enum Resource {
  Cpu,
  Io,
  Memory,
}

impl Resource {
  fn pressure_file(self) -> &'static str {
    match self {
      Resource::Cpu => "/proc/pressure/cpu",
      Resource::Io => "/proc/pressure/io",
      Resource::Memory => "/proc/pressure/memory",
    }
  }
}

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
      cpu: some_total(Resource::Cpu),
      io: some_total(Resource::Io),
      memory: some_total(Resource::Memory),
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
fn some_total(resource: Resource) -> Option<Duration> {
  let text = std::fs::read_to_string(resource.pressure_file()).ok()?;
  let some = text.lines().find(|line| line.starts_with("some "))?;
  let total = some.split_whitespace().find_map(|word| word.strip_prefix("total="))?;
  total.parse().ok().map(Duration::from_micros)
}

/// The 10-second averages of one resource's pressure, as `some=1.23 full=0.45`, or `unavailable` on a kernel without
/// pressure accounting.
pub fn recent_averages(resource: Resource) -> String {
  let Ok(text) = std::fs::read_to_string(resource.pressure_file()) else {
    return "unavailable".to_string();
  };
  text
    .lines()
    .filter_map(|line| {
      let mut words = line.split_whitespace();
      let kind = words.next()?;
      let average = words.find_map(|word| word.strip_prefix("avg10="))?;
      Some(format!("{kind}={average}"))
    })
    .collect::<Vec<_>>()
    .join(" ")
}
