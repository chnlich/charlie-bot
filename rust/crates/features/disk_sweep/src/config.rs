//! The `disk_sweep:` config section: the standing classes the daily sweep selects from, the paths they never select,
//! the run deadline, and the command that names the paths active work still holds.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use charliebot_core::config::{CharlieBotConfig, ConfigSection, SectionModel};
use charliebot_core::git::GIT_DIR_NAME;
use charliebot_core::paths;
use charliebot_core::paths::PYVENV_CFG_NAME;
use serde::{Deserialize, Serialize};

/// The name of the registered `disk_sweep:` config section.
pub const NAME: &str = "disk_sweep";

/// The `disk_sweep:` section. Installed releases get log retention even with no section.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DiskSweepConfig {
  /// A shell command whose stdout is a JSON array of records. A `task_worktrees` or `publish` path that appears in any
  /// string value of any record is kept. A non-zero exit or output that is not a JSON array fails the whole sweep
  /// before it removes anything.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub reference_command: Option<String>,
  /// The classes, keyed by class name. Only release_logs has an implicit entry.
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
  /// Use the daily sweep for installed releases. An explicit class, including a disabled one, wins. A protected path
  /// that covers the logs or lies among them keeps them, so the implicit class stays out rather than fail the sweep of
  /// the other classes; the profile home itself does not count (`standing::release_logs`).
  pub(crate) fn include_release_logs(&mut self, home: &Path, logs: PathBuf, releases: PathBuf) {
    let real =
      |path: &Path| paths::realpath(Path::new(&paths::expanduser(&path.to_string_lossy())));
    let (real_home, real_logs) = (real(home), real(&logs));
    let logs_protected = self.protected.iter().flatten().map(|path| real(path)).any(|path| {
      path != real_home && (real_logs.starts_with(&path) || path.starts_with(&real_logs))
    });
    if self.classes.contains_key(&ClassName::ReleaseLogs)
      || !logs.is_dir()
      || logs.is_symlink()
      || !releases.join("current").is_dir()
      || logs_protected
    {
      return;
    }
    if self.classes.is_empty() {
      self.protected.get_or_insert_with(Vec::new);
      self.run_deadline_seconds.get_or_insert(600);
    }
    self.classes.insert(
      ClassName::ReleaseLogs,
      ClassConfig {
        enabled: true,
        roots: Some(vec![logs]),
        unchanged_hours: Some(7 * 24),
        keep_newest: Some(5),
        releases_dir: Some(releases),
        days: None,
        uv_cache: None,
        chrome_cache: None,
        markers: None,
      },
    );
  }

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
  /// The agent CLIs' transcripts that no session resumes: Claude, charlie-code and codex files, and Devin conversations
  /// (a root that holds the CLI's `sessions.db`).
  Transcripts,
  ImproveEvidence,
  /// Linked worktrees of finished tasks. Its selection reads run records, not a root's children, so it takes no `roots`
  /// and no `unchanged_hours`.
  TaskWorktrees,
  /// The run files of closed and archived sessions, aged from the close. Its paths are the session store's, so it takes
  /// no `roots`; its deletions go through the session-path remover.
  RunFiles,
  /// The transcripts of sessions that closed their task, which a resume id names: deleted once unchanged for `days`.
  /// Its transcripts lie outside session storage, so its deletions go through the sweep's own removal, with the in-use
  /// check. A Devin conversation is deleted by `devin rm` instead.
  ClosedTranscripts,
  /// The rebuildable files of workspace repos, the uv cache and the headless Chrome cache, aged by their idle time.
  Rebuildable,
  /// The entries of the public publish roots, aged by `days`. The index page at a root is never selected (see
  /// `standing::publish`).
  Publish,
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
      Self::RunFiles => "run_files",
      Self::ClosedTranscripts => "closed_transcripts",
      Self::Rebuildable => "rebuildable",
      Self::Publish => "publish",
    }
  }

  /// The age in days a class uses when its config sets no `days`. Only the classes that age by `days` have one.
  pub fn default_days(self) -> Option<u64> {
    match self {
      Self::RunFiles => Some(30),
      Self::ClosedTranscripts => Some(14),
      Self::Rebuildable => Some(7),
      Self::Publish => Some(60),
      _ => None,
    }
  }

  /// Whether the class deletes through the session-path remover, which the server's registration list registers. The
  /// selection refuses such a class while the remover is absent. Only `run_files` deletes session storage.
  pub fn uses_session_remover(self) -> bool {
    matches!(self, Self::RunFiles)
  }
}

/// One class's entry under `classes:`. Each class reads its own keys: `standing::keys` fails the run when a class
/// lacks a key it reads or sets a key it does not read.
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
  /// `pkg_caches`, `task_worktrees` and those aged by `days` reads it; the aged classes have no `unchanged_hours`.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub unchanged_hours: Option<u64>,
  /// The age in days: `run_files` counts it from the close, `closed_transcripts`, `rebuildable` and
  /// `publish` from the last change.
  /// Unset, the class's default applies (see [`ClassName::default_days`]).
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub days: Option<u64>,
  /// `rebuildable`: the uv cache directory whose entries no environment links are selected.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub uv_cache: Option<PathBuf>,
  /// `rebuildable`: the headless Chrome cache directory whose profile directories are selected.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub chrome_cache: Option<PathBuf>,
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
    [Self::PyvenvCfg, Self::Git].into_iter().find(|marker| marker.entry_name() == name).ok_or_else(
      || format!("unknown marker {name}: a marker is {PYVENV_CFG_NAME} or {GIT_DIR_NAME}"),
    )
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

/// The days the `run_files` class keeps a closed session's run files, or `None` while the config does not run it.
pub(crate) fn run_files_retention_days(cfg: &CharlieBotConfig) -> Option<u64> {
  let class = cfg.section::<DiskSweepConfig>(NAME).classes.get(&ClassName::RunFiles)?;
  class.enabled.then(|| class.days.or(ClassName::RunFiles.default_days())).flatten()
}

/// The registered `disk_sweep:` config section.
pub fn section() -> ConfigSection {
  ConfigSection::of::<DiskSweepConfig>(&[])
}
