//! Standing classes: the kinds of path the daily sweep selects, named in the `disk_sweep.classes` config section.
//!
//! `select` runs each enabled standing class over its roots. It admits the entries the class names, runs the guards on
//! each admitted entry, and keeps the entries the class can prove it may select. It removes nothing; `apply` removes
//! what a selection names, after it rechecks each path. A tree with an entry the sweep is refused
//! (`PermissionDenied`) is never selected or removed, and does not stop the run. A list run calls `split_in_use` on the selection, which moves
//! each candidate a live process holds to its `in_use` list; the delete stage makes the same check per path. A guard
//! that cannot run, an entry that resolves outside its root or overlaps a protected path, or a configured class that
//! lacks a key it reads or sets a key it does not read fails the whole selection, so the caller uses no part of it. The
//! session class (`run_files`) deletes through the session path removal hook; a selection that enables it while the
//! hook is not registered fails before any path is looked at. Its entries are checked against the protected paths less
//! its own session store, and must lie in a run directory (see `run_files`). `closed_transcripts` deletes its
//! transcripts with the sweep's own removal. `rebuildable` skips a uv cache whose lock a process holds, and keeps each
//! holder; its delete takes the lock without waiting. The two transcript classes also take a Devin CLI directory as a
//! root (see `devin`): its units are conversations in one database, deleted by the CLI's own command, and a database
//! they cannot read skips that root alone. The scratch classes also keep what the memo or a script of an open session
//! names (see `session_files`). `publish`
//! never selects or removes the index page at its roots (see `publish`).

mod age;
mod apply;
mod closed;
mod cover;
pub mod deadline;
mod devin;
mod evidence;
mod guard_records;
mod guards;
mod in_use;
mod kept;
mod keys;
pub(crate) mod observed;
mod pkg_caches;
mod priority;
mod process_snapshot;
mod publish;
mod rebuildable;
mod rebuildable_files;
pub mod records;
mod references;
mod release_logs;
mod resume_guard;
mod roots;
mod run_files;
mod scripts_dirs;
mod session_files;
pub(crate) mod summary;
#[cfg(test)]
pub(crate) mod tests;
mod tmp;
mod transcripts;
mod types;
mod uv_lock;

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use charliebot_core::config::sessions_dir_in;
use charliebot_core::paths;

#[cfg(test)]
pub(crate) use age::VANISH_WHEN_LISTED;
pub(crate) use age::{Scan, TreeScan};
pub(crate) use apply::apply_with_ledger;
pub use apply::{ApplyContext, ApplyOutcome, apply};
pub(crate) use closed::latest_closed_at;
pub use in_use::split_in_use;

use crate::config::{ClassConfig, ClassName, DiskSweepConfig};
use deadline::Deadline;
use guard_records::GuardRecords;
pub use kept::{Guard, Kept};
use roots::{Child, Vanished, children_of, expanded};
use session_files::SessionFiles;
pub use session_files::SessionFilesReport;
use types::ClassScan;
pub use types::{AgeLine, Candidate, ClassSelection, HostServices, Inputs, SkippedRoot};

/// The selection of every enabled standing class. `expired` is set when the run deadline passed during the scan: the
/// classes then hold what was scanned before the stop, and the caller removes nothing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Selection {
  pub classes: Vec<ClassSelection>,
  pub expired: bool,
  /// What the session-file guard read and kept, when a scratch class ran.
  pub session_files: Option<SessionFilesReport>,
}

/// The protected paths of `config`, resolved. A configured class with no `protected` list fails the selection.
pub fn protected_paths(config: &DiskSweepConfig) -> Result<Vec<PathBuf>> {
  let protected = config
    .protected
    .as_ref()
    .context("disk_sweep.protected is missing: a configured class needs it")?;
  Ok(protected.iter().map(|path| paths::realpath(&expanded(path))).collect())
}

/// The services of this host: the process's user home, `/etc`, and the user's crontab from `crontab -l`.
pub fn host_services() -> HostServices {
  HostServices {
    user_home: PathBuf::from(paths::expanduser("~")),
    etc_dir: PathBuf::from("/etc"),
    crontab_command: references::USER_CRONTAB_COMMAND.to_string(),
    devin_command: "devin".to_string(),
  }
}

/// The selection of every enabled standing class in `config`. A class that is not listed, or is listed with
/// `enabled: false`, does not run. Every configured key is checked before any path is looked at, so a bad key stops
/// the run before the scan. The `task_worktrees` class is not selected here: its run records are read by the sweep that
/// owns them.
pub fn select(config: &DiskSweepConfig, inputs: Inputs, deadline: &Deadline) -> Result<Selection> {
  if config.classes.is_empty() {
    return Ok(Selection::default());
  }
  let protected = protected_paths(config)?;
  if config.run_deadline_seconds.is_none() {
    bail!("disk_sweep.run_deadline_seconds is missing: a configured class needs it");
  }
  for (&class, settings) in &config.classes {
    keys::reject_unread(class, settings)?;
  }
  let enabled: Vec<(ClassName, &ClassConfig)> = config
    .classes
    .iter()
    .filter(|(class, settings)| **class != ClassName::TaskWorktrees && settings.enabled)
    .map(|(&class, settings)| (class, settings))
    .collect();
  for &(class, settings) in &enabled {
    keys::check_required(class, settings)?;
  }
  if inputs.session_remove.is_none()
    && let Some(class) =
      enabled.iter().map(|(class, _)| *class).find(|class| class.uses_session_remover())
  {
    bail!(
      "disk_sweep.classes.{} deletes through the session path removal hook, which is not registered",
      class.as_str()
    );
  }
  if enabled.is_empty() {
    return Ok(Selection::default());
  }
  // The guards read their records once, before any class selects, so an unreadable record stops the run before any path
  // is looked at.
  let records = GuardRecords::load(&inputs)?;
  let mut session_files = if enabled.iter().any(|(class, _)| is_scratch(*class)) {
    let sessions = sessions_dir_in(&inputs.home);
    Some(SessionFiles::load(&sessions, &inputs.services.user_home, inputs.now, deadline)?)
  } else {
    None
  };
  let mut classes = Vec::new();
  let mut expired = false;
  for (class, settings) in enabled {
    if deadline.expired() {
      expired = true;
      break;
    }
    let scan = select_class(
      class,
      settings,
      &protected,
      &inputs,
      deadline,
      &records,
      config.reference_command.as_deref(),
    )?;
    // A candidate that a record names is kept, and the record is reported. A transcript unit is judged whole by its
    // class before this point, so its members are never split here.
    let mut candidates = Vec::new();
    let mut kept = scan.kept;
    for candidate in scan.candidates {
      if deadline.expired() {
        expired = true;
        break;
      }
      if let Some(record) =
        references::naming(&records.references, std::slice::from_ref(&candidate))
      {
        kept.push(Kept::of(class, &candidate.path, Guard::Reference, &record));
      } else if let Some(file) =
        session_files.as_mut().filter(|_| is_scratch(class)).and_then(|f| f.keeping(&candidate))
      {
        kept.push(Kept::of(class, &candidate.path, Guard::SessionFile, &file));
      } else {
        candidates.push(candidate);
      }
    }
    candidates.sort_by(|left, right| left.path.cmp(&right.path));
    kept.sort_by(|left, right| left.path.cmp(&right.path));
    classes.push(ClassSelection {
      class,
      age: age_line(class, settings)?,
      candidates,
      in_use: Vec::new(),
      kept,
      skipped: scan.skipped,
    });
    if scan.expired || expired {
      expired = true;
      break;
    }
  }
  cover::drop_covered_rebuildables(&mut classes);
  Ok(Selection { classes, expired, session_files: session_files.map(SessionFiles::into_report) })
}

/// Whether the class selects scratch or tmp entries, which the session-file guard judges.
fn is_scratch(class: ClassName) -> bool {
  matches!(
    class,
    ClassName::Tmp
      | ClassName::ScriptsDirs
      | ClassName::ScriptsRebuildable
      | ClassName::ImproveEvidence
  )
}

/// The effective uid of this process: the owner a `tmp` entry must have.
pub fn current_uid() -> u32 {
  // SAFETY: geteuid has no preconditions.
  unsafe { libc::geteuid() }
}

/// The lines `disk-sweep list` prints for the standing classes. Each class that ran has a `class` line with its
/// candidate count and their bytes, then one `candidate` row per candidate, then one `in-use` row per candidate a live
/// process holds, then one `kept` row per path a guard keeps, then one `skipped-root` row per root that could not be
/// read. Nothing here is removed.
pub fn list_lines(selections: &[ClassSelection]) -> Vec<String> {
  let mut lines = Vec::new();
  for selection in selections {
    let name = selection.class.as_str();
    let age = age_label(selection.age);
    let bytes: u64 = selection.candidates.iter().map(|candidate| candidate.bytes).sum();
    lines.push(format!("class\t{name}\t{}\t{bytes}\t{age}", selection.candidates.len()));
    for candidate in &selection.candidates {
      lines.push(format!(
        "{name}\t{}\t{}\tcandidate\t{age}",
        paths::display(&candidate.path),
        candidate.bytes
      ));
    }
    for candidate in &selection.in_use {
      lines.push(format!(
        "{name}\t{}\t{}\tin-use\t{age}",
        paths::display(&candidate.path),
        candidate.bytes
      ));
    }
    lines.extend(selection.kept.iter().map(kept::row));
    lines.extend(selection.skipped.iter().map(|skipped| skipped_row(selection.class, skipped)));
  }
  lines
}

/// The `skipped-root` row of one root a class could not read: the class, the root and the reason.
fn skipped_row(class: ClassName, skipped: &SkippedRoot) -> String {
  format!(
    "{}\t{}\tskipped-root\t{}",
    class.as_str(),
    paths::display(&skipped.root),
    skipped.reason.replace(['\t', '\r', '\n'], " ")
  )
}

/// The `skipped-root` rows of every class, in the form `list_lines` prints them. The apply summary prints them.
pub(crate) fn skipped_lines(selections: &[ClassSelection]) -> Vec<String> {
  selections
    .iter()
    .flat_map(|selection| {
      selection.skipped.iter().map(|skipped| skipped_row(selection.class, skipped))
    })
    .collect()
}

/// The `kept` rows that name a uv cache lock holder, in the form `list_lines` prints them. The apply summary prints them, so
/// a run that skipped a uv cache names the process that held its lock.
pub fn lock_lines(selections: &[ClassSelection]) -> Vec<String> {
  selections
    .iter()
    .flat_map(|selection| selection.kept.iter())
    .filter(|kept| kept.guard == Guard::Lock)
    .map(kept::row)
    .collect()
}

/// The age line of a class: `run_files` ages by its session's close, `pkg_caches` has none, and every other class ages by
/// its idle age in hours.
fn age_line(class: ClassName, settings: &ClassConfig) -> Result<AgeLine> {
  match class {
    ClassName::RunFiles => Ok(AgeLine::Closed { days: keys::days(class, settings)? }),
    ClassName::PkgCaches => Ok(AgeLine::None),
    _ => Ok(AgeLine::Unchanged { hours: keys::idle_hours(class, settings)? }),
  }
}

/// The age line a class's output names: `unchanged-<hours>h`, `closed-<days>d`, or `no-age-line` for a class with none.
pub fn age_label(age: AgeLine) -> String {
  match age {
    AgeLine::None => "no-age-line".to_string(),
    AgeLine::Unchanged { hours } => format!("unchanged-{hours}h"),
    AgeLine::Closed { days } => format!("closed-{days}d"),
  }
}

fn select_class(
  class: ClassName,
  settings: &ClassConfig,
  protected: &[PathBuf],
  inputs: &Inputs,
  deadline: &Deadline,
  records: &GuardRecords,
  reference_command: Option<&str>,
) -> Result<ClassScan> {
  match class {
    ClassName::Tmp => children_candidates(class, settings, protected, inputs, deadline, |child| {
      tmp::admits(&child.metadata, inputs.uid)
    }),
    ClassName::ScriptsDirs => {
      children_candidates(class, settings, protected, inputs, deadline, |child| {
        scripts_dirs::admits(&child.metadata)
      })
    }
    ClassName::ImproveEvidence => {
      children_candidates(class, settings, protected, inputs, deadline, |child| {
        evidence::admits(&child.metadata)
      })
    }
    ClassName::Publish => {
      let mut scan =
        children_candidates(class, settings, protected, inputs, deadline, publish::admits)?;
      if let Some(command) = reference_command {
        publish::keep_externally_named(command, &mut scan)?;
      }
      Ok(scan)
    }
    ClassName::ScriptsRebuildable => rebuildable::select(settings, protected, inputs, deadline),
    ClassName::PkgCaches => pkg_caches::select(settings, protected, deadline),
    ClassName::ReleaseLogs => release_logs::select(settings, protected, inputs, deadline),
    ClassName::Transcripts | ClassName::ClosedTranscripts => {
      transcripts::select(class, settings, protected, inputs, deadline, records)
    }
    ClassName::RunFiles => run_files::select(settings, protected, inputs, deadline),
    ClassName::Rebuildable => rebuildable_files::select(settings, protected, inputs, deadline),
    ClassName::TaskWorktrees => {
      unreachable!("task_worktrees is selected by the sweep, not a root's children")
    }
  }
}

/// The candidates of a class whose candidates are the entries of its roots: each entry the class admits, once its
/// guards pass and its tree is unchanged past the age line. An entry is judged by its own path, so a symbolic link
/// directly under a root is a candidate as a link, and its target is never followed.
fn children_candidates(
  class: ClassName,
  settings: &ClassConfig,
  protected: &[PathBuf],
  inputs: &Inputs,
  deadline: &Deadline,
  admits: impl Fn(&Child) -> bool,
) -> Result<ClassScan> {
  let idle_hours = keys::idle_hours(class, settings)?;
  let mut candidates = Vec::new();
  for root in keys::roots(class, settings)? {
    let root = expanded(root);
    let Some(children) = children_of(&root, Vanished::Skip)? else {
      continue;
    };
    let real_root = paths::realpath(&root);
    for child in children {
      if deadline.expired() {
        return Ok(ClassScan { candidates, kept: Vec::new(), skipped: Vec::new(), expired: true });
      }
      if !admits(&child) {
        continue;
      }
      let own = match class {
        ClassName::Publish => publish::check_entry(&real_root, &child.path, protected, None)?,
        _ => guards::check_entry(&real_root, &child.path, protected, None)?,
      };
      let Scan::Tree(scan) = TreeScan::of(&own)? else {
        continue;
      };
      if scan.has_ipc_entry()
        || !age::unchanged_longer_than(inputs.now, idle_hours, scan.newest_nanos)
      {
        continue;
      }
      candidates.push(Candidate {
        path: own,
        bytes: scan.bytes,
        root: real_root.clone(),
        uv_cache: None,
        devin_session: None,
      });
    }
  }
  Ok(ClassScan { candidates, kept: Vec::new(), skipped: Vec::new(), expired: false })
}
