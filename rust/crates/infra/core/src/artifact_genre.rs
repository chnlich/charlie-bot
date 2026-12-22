//! The artifact genres: the page kinds that `charliebot artifact` checks and wraps, and the file name each kind's
//! pages carry.

use std::fmt::{Display, Formatter};

/// An artifact genre. Its `as_str` name is the `--genre` value, the cold-read task value and, followed by `_`, the
/// file-name prefix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Genre {
  Plan,
  Understanding,
  Sitrep,
  Debug,
  Explain,
  Waiting,
}

impl Genre {
  /// Every registered genre, in the order the parser states them.
  pub const ALL: [Genre; 6] = [
    Genre::Plan,
    Genre::Understanding,
    Genre::Sitrep,
    Genre::Debug,
    Genre::Explain,
    Genre::Waiting,
  ];

  /// The genre's name in CLI flags and task records.
  pub fn as_str(self) -> &'static str {
    match self {
      Genre::Plan => "plan",
      Genre::Understanding => "understanding",
      Genre::Sitrep => "sitrep",
      Genre::Debug => "debug",
      Genre::Explain => "explain",
      Genre::Waiting => "waiting",
    }
  }

  /// The prefix of the file name of this genre's pages.
  pub fn file_prefix(self) -> &'static str {
    match self {
      Genre::Plan => "plan_",
      Genre::Understanding => "understanding_",
      Genre::Sitrep => "sitrep_",
      Genre::Debug => "debug_",
      Genre::Explain => "explain_",
      Genre::Waiting => "waiting_",
    }
  }
}

impl Display for Genre {
  fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
    f.write_str(self.as_str())
  }
}
