//! The types a standing selection passes between its classes: the inputs a run reads, and the candidates and class
//! selections it returns. This module is a leaf, so each class names these types without importing the module that
//! dispatches to it.

use super::age::TreeScan;
use std::path::{Path, PathBuf};

use charliebot_services::session_path_removal::SessionPathRemovalFn;
use chrono::{DateTime, Utc};

use super::kept::Kept;
use crate::config::ClassName;

/// What a selection reads besides the config: the time the age lines are measured at, the uid whose `tmp` entries it
/// admits, the profile home, the host's services, and the hook that removes a session path. The guards read the home's
/// sessions, pending triggers, host config and cron files, and the services' systemd units and crontabs. The caller
/// passes the real values; a test passes its own. A selection that enables `run_files` fails while `session_remove` is
/// `None`.
#[derive(Clone, Debug)]
pub struct Inputs {
  pub now: DateTime<Utc>,
  pub uid: u32,
  pub home: PathBuf,
  pub services: HostServices,
  pub session_remove: Option<SessionPathRemovalFn>,
  /// The `accounts.codex` homes, whose `sessions` directories are codex transcript roots beside `.codex`.
  pub codex_homes: Vec<PathBuf>,
}

/// The places of the host's services that a selection and its delete stage reach: the user's home, the system's
/// configuration directory and the user's crontab command, which the reference guard reads, and the Devin CLI. A test
/// points each at its own fixture.
#[derive(Clone, Debug)]
pub struct HostServices {
  /// The user's home: what `%h` in a unit file, and `~/`, `$HOME` and `${HOME}` in a crontab, name. The user's units
  /// are read from under it.
  pub user_home: PathBuf,
  /// The system's configuration directory, `/etc` on a host. The system's units and crontabs are read from under it.
  pub etc_dir: PathBuf,
  /// The shell command that prints the user's crontab. It runs with `LC_ALL=C`.
  pub crontab_command: String,
  /// The Devin CLI program that deletes a Devin conversation.
  pub devin_command: String,
}

/// The age a class's candidates must cross before a selection names them. `Unchanged` is the idle age in hours: the
/// candidate's newest entry is older than it. `Closed` is the age in days since the candidate's session closed. `None`
/// marks a class with no age line, whose candidates are judged by its guards alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgeLine {
  None,
  Unchanged { hours: u64 },
  Closed { days: u64 },
}

/// A path that a class admits and whose guards, age line and proof keep.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
  /// The entry's own path: its root's resolved path, then its name. A symbolic link is named by its link.
  pub path: PathBuf,
  /// The candidate's listed bytes: the allocated blocks of each inode whose every link lies in its tree. Removing the
  /// tree alone frees them; a link outside the tree keeps its inode's blocks.
  pub bytes: u64,
  /// The class root the entry was admitted under, resolved. The delete stage rechecks the entry against it.
  pub root: PathBuf,
  /// The uv cache an unlinked entry of the cache lies under. The delete stage removes the entry only while it holds that
  /// cache's lock exclusively, without waiting, and no file of the entry has a second link. `None` for every other entry.
  pub uv_cache: Option<PathBuf>,
  /// The exact id of the Devin conversation the candidate is. `path` is then `<root>/<id>`, which is not a file: the
  /// delete stage hands the id to `devin rm` and frees no bytes. `None` for every other entry.
  pub devin_session: Option<String>,
}

impl Candidate {
  /// The candidate that is a tree on disk: `path` with the bytes of its `scan`, admitted under `root`.
  pub(super) fn of_tree(path: PathBuf, scan: &TreeScan, root: &Path) -> Self {
    Self { path, bytes: scan.bytes, root: root.to_path_buf(), uv_cache: None, devin_session: None }
  }
}

/// A root whose units a class could not read, with the reason. Nothing of it is selected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkippedRoot {
  pub root: PathBuf,
  pub reason: String,
}

/// The selection of one class that ran: its candidates in path order, and the paths its guards kept in path order.
/// `in_use` holds the candidates that a live process holds, which only a list run moves out of `candidates`; the delete
/// stage checks the same paths itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClassSelection {
  pub class: ClassName,
  pub age: AgeLine,
  pub candidates: Vec<Candidate>,
  pub in_use: Vec<Candidate>,
  pub kept: Vec<Kept>,
  pub skipped: Vec<SkippedRoot>,
}

/// How a unit is judged: the time the age line is measured at, the line in hours, the class its kept members are reported
/// under, and whether the resume guard applies. The closed-transcripts class judges its units with the resume guard off,
/// because `owned_by_closed` has already checked each owner.
#[derive(Clone, Copy)]
pub(super) struct Judge {
  pub(super) now: DateTime<Utc>,
  pub(super) hours: u64,
  pub(super) class: ClassName,
  pub(super) resume: bool,
}

/// What one class's scan produced: its candidates, the paths its guards kept, and whether the run deadline stopped it
/// before its last entry.
pub(super) struct ClassScan {
  pub(super) candidates: Vec<Candidate>,
  pub(super) kept: Vec<Kept>,
  pub(super) skipped: Vec<SkippedRoot>,
  pub(super) expired: bool,
}
