//! The keep report: each path a guard keeps once it has passed the age line, with the record that names it. `disk-sweep
//! list` prints one `kept` row per path, so a comparison with another sweep can prove each path it keeps. A transcript unit
//! that a guard keeps reports each of its members.

use std::path::{Path, PathBuf};

use crate::config::ClassName;

/// The guard that keeps a path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Guard {
  /// A session or run record names the transcript's resume id.
  Resume,
  /// A pending trigger, the host config, a cron file, a systemd unit or a crontab names the path.
  Reference,
  /// The memo or a script of an open session names the path.
  SessionFile,
  /// A process holds the uv cache's lock, so the cache is skipped for the run. The record is the holder's `cmdline` file.
  Lock,
}

impl Guard {
  /// The word a `kept` row names the guard by.
  pub fn as_str(self) -> &'static str {
    match self {
      Self::Resume => "resume",
      Self::Reference => "reference",
      Self::SessionFile => "session-file",
      Self::Lock => "lock",
    }
  }
}

/// A path a guard keeps: its class, its path, the guard, and the file of the record that names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Kept {
  pub class: ClassName,
  pub path: PathBuf,
  pub guard: Guard,
  pub record: PathBuf,
}

impl Kept {
  /// The keep of `path` by `guard`, through the record file `record`.
  pub(super) fn of(class: ClassName, path: &Path, guard: Guard, record: &Path) -> Self {
    Self { class, path: path.to_path_buf(), guard, record: record.to_path_buf() }
  }
}

/// The `kept` row of one keep: its class, path, guard, the word `kept`, and the record file.
pub(super) fn row(kept: &Kept) -> String {
  format!(
    "{}\t{}\t{}\tkept\t{}",
    kept.class.as_str(),
    charliebot_core::paths::display(&kept.path),
    kept.guard.as_str(),
    charliebot_core::paths::display(&kept.record)
  )
}
