//! The usage ledger's place in a snapshot: the live `ledger.sqlite3`, `-wal` and `-shm` are left out, and a
//! consistent copy made with SQLite's online backup rides the snapshot as `ledger.backup.sqlite3` beside them.
//! [`crate::backup::ResticSettings::restore_paths`] renames the staged copy into the ledger's place on restore.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use charliebot_core::home::default_ledger_path;
use charliebot_store::sqlite_copy::consistent_copy;

/// The staged copy's file name: the ledger's sibling, so a restore lands it beside where the live file would sit.
pub const LEDGER_COPY_NAME: &str = "ledger.backup.sqlite3";

/// The ledger's live path under `home` and the staged copy's path.
pub fn paths(home: &Path) -> (PathBuf, PathBuf) {
  let live = default_ledger_path(home);
  (live.clone(), live.with_file_name(LEDGER_COPY_NAME))
}

/// The restic patterns that leave the live ledger files out of the snapshot. The staged copy's name does not match
/// them.
pub fn live_file_patterns(home: &Path) -> Vec<String> {
  let (live, _) = paths(home);
  let live = live.to_string_lossy().into_owned();
  vec![live.clone(), format!("{live}-wal"), format!("{live}-shm")]
}

/// Writes the staged copy of the home's ledger for the snapshot to read, and returns its path. `None` when the home
/// has no ledger: a missing ledger does not fail the backup, and any staged file an earlier run left is removed so
/// a partial copy cannot ride a later snapshot. A failed copy removes its partial file before it returns the error,
/// so the snapshot never holds a torn ledger a restore would install.
pub fn stage(home: &Path) -> anyhow::Result<Option<PathBuf>> {
  let (live, staged) = paths(home);
  if live.parent().is_some_and(Path::is_symlink) {
    bail!("the usage directory is a symlink and restic only saves the link");
  }
  if !live.is_file() {
    remove_if_present(&staged)?;
    return Ok(None);
  }
  // A copy an earlier, killed run left behind is replaced, never appended to.
  remove_if_present(&staged)?;
  require_room(&live)?;
  match consistent_copy(&live, &staged) {
    Ok(()) => Ok(Some(staged)),
    Err(error) => {
      if let Err(cleanup) = remove_if_present(&staged) {
        return Err(error.context(format!(
          "and the partial copy at {} could not be removed either: {cleanup:#}",
          staged.display()
        )));
      }
      Err(error.context(format!("copying the usage ledger {}", live.display())))
    }
  }
}

/// Refuses the copy unless the ledger's filesystem has room for it twice over, so the copy cannot fill the disk
/// under the hourly usage job or the other writers.
fn require_room(live: &Path) -> anyhow::Result<()> {
  let mut wal = live.as_os_str().to_owned();
  wal.push("-wal");
  let size = fs::metadata(live)?.len() + fs::metadata(&wal).map_or(0, |meta| meta.len());
  let stat = nix::sys::statvfs::statvfs(live)
    .with_context(|| format!("reading the free space of {}", live.display()))?;
  #[allow(clippy::useless_conversion)]
  let free = u64::from(stat.blocks_available()) * u64::from(stat.fragment_size());
  if free < size.saturating_mul(2) {
    bail!("not enough free space: the copy needs twice the ledger's {size} bytes, {free} are free");
  }
  Ok(())
}

/// Removes the staged copy once the snapshot has read it, so copies do not pile up in the home. A missing file is
/// not an error.
pub fn cleanup(staged: &Path) -> anyhow::Result<()> {
  remove_if_present(staged)
}

/// Renames the restored staged copy into the ledger's place when the restore brought `usage/` and no live-named
/// ledger came with it. A snapshot taken before the staged copy existed holds the live files themselves, and a
/// `--path` restore that skipped `usage/` brings neither.
pub fn adopt(home: &Path, target: &Path) -> anyhow::Result<()> {
  let (live, staged) = paths(home);
  let (Ok(live), Ok(staged)) = (live.strip_prefix(home), staged.strip_prefix(home)) else {
    return Ok(());
  };
  let staged = target.join(staged);
  if staged.parent().is_some_and(Path::is_symlink) || staged.is_symlink() || !staged.is_file() {
    return Ok(());
  }
  let live = target.join(live);
  if live.exists() {
    return Ok(());
  }
  fs::rename(&staged, &live).with_context(|| {
    format!("renaming the restored ledger copy {} into place", staged.display())
  })?;
  Ok(())
}

/// `path` removed when it exists; a missing path is already the wanted state.
fn remove_if_present(path: &Path) -> anyhow::Result<()> {
  match fs::remove_file(path) {
    Ok(()) => Ok(()),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
    Err(error) => Err(error).with_context(|| format!("removing {}", path.display())),
  }
}
