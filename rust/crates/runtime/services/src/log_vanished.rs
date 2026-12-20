//! A listed usage log that a disk sweep deleted before the read reached it.

use std::fmt::{Display, Formatter};
use std::path::PathBuf;

/// A listed log that is gone at its stat or open, because a disk sweep deleted it after the
/// listing. Only the Claude transcript reader returns it. The capture skips such a log, as it
/// skips a log that the listing never named.
#[derive(Debug)]
pub struct LogVanished {
  pub path: PathBuf,
}

impl Display for LogVanished {
  fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
    write!(f, "{} was deleted after its listing", self.path.display())
  }
}

impl std::error::Error for LogVanished {}
