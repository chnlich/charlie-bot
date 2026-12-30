//! The host's pressure stalls, to tell how contended the host was. This module is the one reader of the kernel's
//! pressure files. It keeps each file open, so a reading costs one read and no path walk.

use std::fs::File;
use std::os::unix::fs::FileExt;
use std::sync::OnceLock;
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

  /// The pressure file's text now, read into `buffer`. None on a kernel without pressure accounting.
  fn read(self, buffer: &mut PressureText) -> Option<&str> {
    static FILES: [OnceLock<Option<File>>; 3] = [const { OnceLock::new() }; 3];
    let file = FILES[self as usize].get_or_init(|| File::open(self.pressure_file()).ok());
    let len = file.as_ref()?.read_at(buffer, 0).ok()?;
    std::str::from_utf8(&buffer[..len]).ok()
  }

  /// The time that tasks were stalled on the resource, since boot: the `total=` microseconds of the file's `some`
  /// line. The kernel averages it over the busy processors, so a stall on one of ten adds a tenth of its length. None
  /// on a kernel without pressure accounting.
  pub fn stalled(self) -> Option<Duration> {
    let mut buffer = PRESSURE_TEXT;
    let some = self.read(&mut buffer)?.lines().find(|line| line.starts_with("some "))?;
    let total = some.split_whitespace().find_map(|word| word.strip_prefix("total="))?;
    total.parse().ok().map(Duration::from_micros)
  }
}

/// Room for a pressure file: two lines of three percentages and a number of at most 20 digits.
type PressureText = [u8; 256];

const PRESSURE_TEXT: PressureText = [0; 256];

/// [`Resource::stalled`] of every resource.
#[derive(Clone, Copy, Debug)]
pub struct HostStall {
  pub cpu: Option<Duration>,
  pub io: Option<Duration>,
  pub memory: Option<Duration>,
}

impl HostStall {
  pub fn now() -> Self {
    Self {
      cpu: Resource::Cpu.stalled(),
      io: Resource::Io.stalled(),
      memory: Resource::Memory.stalled(),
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

/// The 10-second averages of one resource's pressure, as `some=1.23 full=0.45`, or `unavailable` on a kernel without
/// pressure accounting.
pub fn recent_averages(resource: Resource) -> String {
  let mut buffer = PRESSURE_TEXT;
  let Some(text) = resource.read(&mut buffer) else {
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
