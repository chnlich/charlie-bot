//! The live SQLite databases a snapshot holds a consistent copy of: the usage ledger and the state database.
//! Each live file and its `-wal` and `-shm` stay out of the snapshot, and a copy made with SQLite's online
//! backup rides it beside the live file under a `.backup` name — `usage/ledger.sqlite3` rides as
//! `usage/ledger.backup.sqlite3`, `state.sqlite3` as `state.backup.sqlite3`.
//! [`crate::backup::ResticSettings::restore_paths`] renames a staged copy into the live file's place when the
//! restore brought no live file.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use charliebot_agents::transport::rotation;
use charliebot_core::fsutil::free_bytes;
use charliebot_core::home::default_ledger_path;
use charliebot_store::sqlite_copy::consistent_copy;

/// A live SQLite database the snapshot stages a copy of.
pub struct Database {
  /// What the database is, for messages: "the usage ledger".
  pub label: &'static str,
  /// The live path under the home.
  pub live: PathBuf,
}

impl Database {
  /// `label` names the database in messages; `live` is its path under the home.
  pub fn new(label: &'static str, live: PathBuf) -> Database {
    Database { label, live }
  }

  /// The staged copy's path beside the live file.
  pub fn staged_path(&self) -> PathBuf {
    self.live.with_extension("backup.sqlite3")
  }

  /// The restic patterns that leave the live file, its WAL sidecars and any stamped set-aside copies of a
  /// rebuilt database (`<live>.<UTC stamp>` and its sidecars) out of the snapshot. The staged copy's name does
  /// not match them.
  pub fn live_file_patterns(&self) -> Vec<String> {
    let live = self.live.to_string_lossy().into_owned();
    vec![
      live.clone(),
      format!("{live}-wal"),
      format!("{live}-shm"),
      format!("{live}.[0-9]*"),
      format!("{live}-wal.[0-9]*"),
      format!("{live}-shm.[0-9]*"),
    ]
  }

  /// Writes the staged copy of the live database for the snapshot to read, and answers `true`. `false` when the
  /// home has no live file: a missing database does not fail the backup, and any staged file an earlier run left
  /// is removed so a partial copy cannot ride a later snapshot. A failed copy removes its partial file before it
  /// returns the error, so the snapshot never holds a torn file a restore would install.
  pub fn stage(&self) -> anyhow::Result<bool> {
    if let Some(parent) = self.live.parent().filter(|parent| parent.is_symlink()) {
      bail!("{} is a symlink and restic only saves the link", parent.display());
    }
    let staged = self.staged_path();
    self.cleanup()?;
    if !self.live.try_exists()? {
      return Ok(false);
    }
    require_room(&self.live, self.label)?;
    match consistent_copy(&self.live, &staged) {
      Ok(()) => Ok(true),
      Err(error) => {
        if let Err(cleanup) = self.cleanup() {
          return Err(error.context(format!(
            "and the partial copy at {} could not be removed either: {cleanup:#}",
            staged.display()
          )));
        }
        Err(error.context(format!("copying {} {}", self.label, self.live.display())))
      }
    }
  }

  /// Removes the staged copy once the snapshot has read it, so copies do not pile up in the home. A missing file
  /// is not an error.
  pub fn cleanup(&self) -> anyhow::Result<()> {
    let staged = self.staged_path();
    remove_if_present(&staged)?;
    // A killed SQLite backup can leave a rollback journal beside the unfinished database.
    for suffix in ["-journal", "-wal", "-shm"] {
      let mut path = staged.as_os_str().to_owned();
      path.push(suffix);
      remove_if_present(Path::new(&path))?;
    }
    Ok(())
  }

  /// Renames the restored staged copy into the live file's place when the restore brought the live file's
  /// directory and no live-named file came with it. A snapshot taken before the staged copy existed holds the
  /// live files themselves, and a `--path` restore that skipped the directory brings neither.
  pub fn adopt(&self, home: &Path, target: &Path) -> anyhow::Result<()> {
    let copy_path = self.staged_path();
    let (Ok(live), Ok(staged)) = (self.live.strip_prefix(home), copy_path.strip_prefix(home))
    else {
      return Ok(());
    };
    let staged_path = target.join(staged);
    // A directory the snapshot restored as a symlink must not carry the rename outside the target. `target`
    // itself is the caller's choice, never one of those directories: a database staged at the target's root
    // has no intermediate directory to check.
    let through_symlink = staged.parent().is_some_and(|dir| {
      dir
        .ancestors()
        .filter(|ancestor| !ancestor.as_os_str().is_empty())
        .any(|ancestor| target.join(ancestor).is_symlink())
    });
    if through_symlink || staged_path.is_symlink() || !staged_path.is_file() {
      return Ok(());
    }
    let live = target.join(live);
    if live.exists() {
      return Ok(());
    }
    fs::rename(&staged_path, &live).with_context(|| {
      format!("renaming {}'s restored copy {} into place", self.label, staged_path.display())
    })?;
    Ok(())
  }
}

/// The live databases a snapshot holds a consistent copy of.
pub fn databases(home: &Path) -> Vec<Database> {
  vec![
    Database::new("the usage ledger", default_ledger_path(home)),
    Database::new("the state database", home.join(charliebot_state_db::FILE_NAME)),
  ]
}

/// Refuses the copy unless the live file's filesystem has room for it twice over, so the copy cannot fill the
/// disk under the database's writers.
fn require_room(live: &Path, label: &str) -> anyhow::Result<()> {
  let mut wal = live.as_os_str().to_owned();
  wal.push("-wal");
  let size = fs::metadata(live)?.len() + fs::metadata(&wal).map_or(0, |meta| meta.len());
  let free = free_bytes(live)?;
  if free < size.saturating_mul(2) {
    bail!("not enough free space: the copy needs twice {label}'s {size} bytes, {free} are free");
  }
  Ok(())
}

/// `path` removed when it exists; a missing path is already the wanted state.
fn remove_if_present(path: &Path) -> anyhow::Result<()> {
  rotation::remove_if_present(path).with_context(|| format!("removing {}", path.display()))
}
