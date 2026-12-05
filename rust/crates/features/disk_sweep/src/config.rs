//! The `disk_sweep:` config section: the standing classes the daily sweep selects from, the paths they never select,
//! the run deadline, and the command that names the paths active work still holds.

use std::collections::BTreeMap;
use std::path::PathBuf;

use charliebot_core::config::{ConfigSection, SectionModel};
use charliebot_core::git::GIT_DIR_NAME;
use serde::{Deserialize, Serialize};

/// The name of the registered `disk_sweep:` config section.
pub const NAME: &str = "disk_sweep";

/// The `disk_sweep:` section. Unset, the sweep runs no class and no external reference check.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DiskSweepConfig {
  /// A shell command whose stdout is a JSON array of records. A candidate path that appears in any string value of
  /// any record is kept. A non-zero exit or output that is not a JSON array fails the whole sweep before it removes
  /// anything.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub reference_command: Option<String>,
  /// The classes, keyed by class name. A class that is not listed does not run.
  #[serde(default)]
  pub classes: BTreeMap<ClassName, ClassConfig>,
  /// Paths that no standing class may select, contain or sit under. Required once `classes` names a class: a run
  /// with a class and no `protected` list fails, and no default stands in for the list.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub protected: Option<Vec<PathBuf>>,
  /// The longest a run may take, in seconds, counted from the handler's start. Required once `classes` names a class,
  /// as `protected` is.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub run_deadline_seconds: Option<u64>,
}

impl DiskSweepConfig {
  /// Whether the `task_worktrees` class is configured and on. Host config that does not name it leaves linked worktrees
  /// alone, so the sweep never reads their run records.
  pub fn task_worktrees_enabled(&self) -> bool {
    self.classes.get(&ClassName::TaskWorktrees).is_some_and(|class| class.enabled)
  }
}

impl SectionModel for DiskSweepConfig {
  const KEY: &'static str = NAME;
}

/// A class: a kind of path the sweep may select. Its name is its key under `classes:`.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ClassName {
  Tmp,
  ScriptsDirs,
  ScriptsRebuildable,
  PkgCaches,
  ReleaseLogs,
  Transcripts,
  ImproveEvidence,
  /// Linked worktrees of finished tasks. Its selection reads run records, not a root's children, so it takes no `roots`
  /// and no `unchanged_hours`.
  TaskWorktrees,
}

impl ClassName {
  /// The class's config key, which is also its name in the list output.
  pub fn as_str(self) -> &'static str {
    match self {
      Self::Tmp => "tmp",
      Self::ScriptsDirs => "scripts_dirs",
      Self::ScriptsRebuildable => "scripts_rebuildable",
      Self::PkgCaches => "pkg_caches",
      Self::ReleaseLogs => "release_logs",
      Self::Transcripts => "transcripts",
      Self::ImproveEvidence => "improve_evidence",
      Self::TaskWorktrees => "task_worktrees",
    }
  }
}

/// One class's entry under `classes:`. Each class reads its own keys: `standing::keys` fails the run when a class
/// lacks a key it reads or sets a key it does not read. A standing class reads `roots` and `unchanged_hours`;
/// `task_worktrees` reads neither.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ClassConfig {
  /// The switch that pauses the class: `false` keeps it from running. Unset, the class is on.
  #[serde(default = "enabled_by_default")]
  pub enabled: bool,
  /// The directories whose children the class considers. A leading `~` is the home directory. Required by every
  /// class but `task_worktrees`, which takes none.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub roots: Option<Vec<PathBuf>>,
  /// A child is selected once no entry in its tree has changed for longer than this many hours. Every class but
  /// `pkg_caches` and `task_worktrees` reads it; neither has an age line.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub unchanged_hours: Option<u64>,
  /// `scripts_rebuildable`: the proofs a directory may pass, one per marker.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub markers: Option<Vec<Marker>>,
  /// `release_logs`: the newest entries of each root that are kept whatever their age.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub keep_newest: Option<usize>,
  /// `release_logs`: the release root whose `current` link and rollback release name the logs to keep.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub releases_dir: Option<PathBuf>,
}

/// The name of the file that makes its directory a Python environment, as a `pyvenv.cfg` marker names it.
pub const PYVENV_CFG_NAME: &str = "pyvenv.cfg";

/// A marker that `scripts_rebuildable` reads. A `pyvenv.cfg` file makes its directory a Python environment. A `.git`
/// directory makes its directory a clone, which is a candidate only when git proves it rebuildable.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(try_from = "String", into = "String")]
pub enum Marker {
  PyvenvCfg,
  Git,
}

impl Marker {
  /// The name the config spells the marker with, which is also the name of the file or directory that holds it.
  fn entry_name(self) -> &'static str {
    match self {
      Self::PyvenvCfg => PYVENV_CFG_NAME,
      Self::Git => GIT_DIR_NAME,
    }
  }
}

impl TryFrom<String> for Marker {
  type Error = String;

  fn try_from(name: String) -> Result<Self, Self::Error> {
    [Self::PyvenvCfg, Self::Git]
      .into_iter()
      .find(|marker| marker.entry_name() == name)
      .ok_or_else(|| format!("unknown marker {name}: a marker is {PYVENV_CFG_NAME} or {GIT_DIR_NAME}"))
  }
}

impl From<Marker> for String {
  fn from(marker: Marker) -> Self {
    marker.entry_name().to_string()
  }
}

fn enabled_by_default() -> bool {
  true
}

/// The registered `disk_sweep:` config section.
pub fn section() -> ConfigSection {
  ConfigSection::of::<DiskSweepConfig>(&[])
}
