//! The types a standing selection passes between its classes: the inputs a run reads, and the candidates and class
//! selections it returns. This module is a leaf, so each class names these types without importing the module that
//! dispatches to it.

use std::path::PathBuf;

use chrono::{DateTime, Utc};

use crate::config::ClassName;

/// What a selection reads besides the config: the time the age lines are measured at, and the uid whose `tmp` entries
/// it admits. The caller passes the real values; a test passes its own.
#[derive(Clone, Copy, Debug)]
pub struct Inputs {
  pub now: DateTime<Utc>,
  pub uid: u32,
}

/// A path that a class admits and whose guards, age line and proof keep.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
  pub path: PathBuf,
  /// The allocated bytes of the candidate's tree.
  pub bytes: u64,
}

/// The selection of one class that ran: its candidates in path order. `unchanged_hours` is `None` for a class with no
/// age line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClassSelection {
  pub class: ClassName,
  pub unchanged_hours: Option<u64>,
  pub candidates: Vec<Candidate>,
}
