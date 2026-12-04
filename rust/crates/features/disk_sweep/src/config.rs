//! The `disk_sweep:` config section: the standing classes the daily sweep selects from, the paths they never select,
//! the run deadline, and the command that names the paths active work still holds.

use std::collections::BTreeMap;
use std::path::PathBuf;

use charliebot_core::config::{ConfigSection, SectionModel};
use serde::{Deserialize, Serialize};

/// The name of the registered `disk_sweep:` config section.
pub const NAME: &str = "disk_sweep";

/// The `disk_sweep:` section. Unset, the sweep runs no standing class and no external reference check.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DiskSweepConfig {
  /// A shell command whose stdout is a JSON array of records. A candidate path that appears in any string value of
  /// any record is kept. A non-zero exit or output that is not a JSON array fails the whole sweep before it removes
  /// anything.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub reference_command: Option<String>,
  /// The standing classes, keyed by class name. A class that is not listed does not run.
  #[serde(default)]
  pub classes: BTreeMap<ClassName, ClassConfig>,
  /// Paths that no standing class may select, contain or sit under. Required once `classes` names a class: a run
  /// with a class and no `protected` list fails, and no default stands in for the list.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub protected: Option<Vec<PathBuf>>,
  /// The longest a run may take, in seconds. Required once `classes` names a class, as `protected` is.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub run_deadline_seconds: Option<u64>,
}

impl SectionModel for DiskSweepConfig {
  const KEY: &'static str = NAME;
}

/// A standing class: a fixed kind of path the daily sweep may select. Its name is its key under `classes:`.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ClassName {
  Tmp,
  ScriptsDirs,
  ImproveEvidence,
}

impl ClassName {
  /// The class's config key, which is also its name in the list output.
  pub fn as_str(self) -> &'static str {
    match self {
      Self::Tmp => "tmp",
      Self::ScriptsDirs => "scripts_dirs",
      Self::ImproveEvidence => "improve_evidence",
    }
  }
}

/// One class's entry under `classes:`.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ClassConfig {
  /// The switch that pauses the class: `false` keeps it from running. Unset, the class is on.
  #[serde(default = "enabled_by_default")]
  pub enabled: bool,
  /// The directories whose children the class considers. A leading `~` is the home directory.
  pub roots: Vec<PathBuf>,
  /// A child is selected once no entry in its tree has changed for longer than this many hours.
  pub unchanged_hours: u64,
}

fn enabled_by_default() -> bool {
  true
}

/// The registered `disk_sweep:` config section.
pub fn section() -> ConfigSection {
  ConfigSection::of::<DiskSweepConfig>(&[])
}
