//! The types a standing selection passes between its classes: the inputs a run reads, and the candidates and class
//! selections it returns. This module is a leaf, so each class names these types without importing the module that
//! dispatches to it.

use std::path::PathBuf;

use chrono::{DateTime, Utc};

use super::kept::Kept;
use crate::config::ClassName;

/// What a selection reads besides the config: the time the age lines are measured at, the uid whose `tmp` entries it
/// admits, and the profile home. The guards read the home's sessions, pending triggers, host config and cron files.
/// The caller passes the real values; a test passes its own.
#[derive(Clone, Debug)]
pub struct Inputs {
  pub now: DateTime<Utc>,
  pub uid: u32,
  pub home: PathBuf,
}

/// A path that a class admits and whose guards, age line and proof keep.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
  /// The entry's own path: its root's resolved path, then its name. A symbolic link is named by its link.
  pub path: PathBuf,
  /// The allocated bytes of the candidate's tree.
  pub bytes: u64,
  /// The class root the entry was admitted under, resolved. The delete stage rechecks the entry against it.
  pub root: PathBuf,
}

/// The selection of one class that ran: its candidates in path order, and the paths its guards kept in path order.
/// `unchanged_hours` is `None` for a class with no age line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClassSelection {
  pub class: ClassName,
  pub unchanged_hours: Option<u64>,
  pub candidates: Vec<Candidate>,
  pub kept: Vec<Kept>,
}

/// What one class's scan produced: its candidates, the paths its guards kept, and whether the run deadline stopped it
/// before its last entry.
pub(super) struct ClassScan {
  pub(super) candidates: Vec<Candidate>,
  pub(super) kept: Vec<Kept>,
  pub(super) expired: bool,
}
