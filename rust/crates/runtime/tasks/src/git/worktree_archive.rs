//! Archives a task worktree's untracked and ignored files into its run directory before the worktree is removed.
//!
//! A run can leave evidence in its worktree that no declared output names: a judgment, a review record, a file under
//! `.venv`. Removing the worktree deletes that evidence, so the removal copies it first into
//! `<run dir>/worktree_archive/` under the same relative paths. The copy fails closed: an archive over `WORKTREE_ARCHIVE_CAP_BYTES`, or a copy that
//! fails, returns an error, and the caller keeps the worktree as it is.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, anyhow, bail};

use super::process::{GitProcError, SUBPROCESS_GIT_READ_TIMEOUT_ASYNC, git_proc_bytes};
use charliebot_core::paths;

/// The directory under the run directory that holds one worktree's archived files.
pub(crate) const WORKTREE_ARCHIVE_DIR_NAME: &str = "worktree_archive";
/// The most bytes one worktree's archive may hold. An archive over this size keeps the worktree.
const WORKTREE_ARCHIVE_CAP_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Directory names that mark rebuildable caches or build output, at any depth. They are not archived.
const EXCLUDED_DIR_NAMES: [&str; 5] =
  [".uv-cache", ".pixi-cache", paths::PIXI_ENV_DIR_NAME, "target", "node_modules"];
/// The entries of a root `.venv` that make up the installed environment, rebuilt from the lock. The rest of `.venv`
/// (for example evidence a run wrote there) is archived.
const VENV_INSTALL_DIR_NAMES: [&str; 5] = ["bin", "lib", "lib64", "include", "share"];

/// Archive the untracked and ignored files of the worktree at `wt_path` into `run_dir`. Nothing is written when no
/// file qualifies. An error means the archive is incomplete and the worktree must be kept.
pub(crate) async fn archive_worktree_files(
  wt_path: &Path,
  run_dir: &Path,
  thread_id: &str,
) -> anyhow::Result<()> {
  archive_with_cap(
    wt_path,
    &run_dir.join(WORKTREE_ARCHIVE_DIR_NAME),
    WORKTREE_ARCHIVE_CAP_BYTES,
    thread_id,
  )
  .await
}

async fn archive_with_cap(
  wt_path: &Path,
  archive_dir: &Path,
  cap_bytes: u64,
  thread_id: &str,
) -> anyhow::Result<()> {
  let result = archive_inner(wt_path, archive_dir, cap_bytes, thread_id).await;
  if let Err(error) = &result {
    tracing::warn!(
      target: "charliebot_tasks",
      thread_id,
      path = %wt_path.display(),
      error = %error,
      "worktree_archive_failed"
    );
  }
  result
}

async fn archive_inner(
  wt_path: &Path,
  archive_dir: &Path,
  cap_bytes: u64,
  thread_id: &str,
) -> anyhow::Result<()> {
  let listed = list_archivable(wt_path).await?;
  let wt = wt_path.to_path_buf();
  let dest = archive_dir.to_path_buf();
  let thread = thread_id.to_string();
  tokio::task::spawn_blocking(move || copy_files(&wt, &listed, &dest, cap_bytes, &thread))
    .await
    .expect("archive copy task completes")
}

/// The untracked and ignored files of the worktree that are archived, relative to it. Symbolic links are listed as
/// links; a nested repository (listed with a trailing slash) is its own tree and is not archived.
async fn list_archivable(wt_path: &Path) -> anyhow::Result<Vec<PathBuf>> {
  let mut listed = Vec::new();
  for args in [
    &["ls-files", "-z", "--others", "--exclude-standard"][..],
    &["ls-files", "-z", "--others", "--ignored", "--exclude-standard"][..],
  ] {
    let proc =
      git_proc_bytes(wt_path, args, SUBPROCESS_GIT_READ_TIMEOUT_ASYNC).await.map_err(|error| {
        match error {
          GitProcError::TimedOut => anyhow!("git ls-files timed out in {}", wt_path.display()),
          GitProcError::Spawn(error) => {
            anyhow!("git ls-files failed to spawn in {}: {error}", wt_path.display())
          }
        }
      })?;
    if proc.returncode != 0 {
      bail!(
        "git ls-files failed in {}: {}",
        wt_path.display(),
        String::from_utf8_lossy(&proc.stderr).trim()
      );
    }
    let stdout = String::from_utf8_lossy(&proc.stdout);
    for entry in stdout.split('\0').filter(|entry| !entry.is_empty() && !entry.ends_with('/')) {
      let relative = PathBuf::from(entry);
      if is_archivable(&relative) {
        listed.push(relative);
      }
    }
  }
  Ok(listed)
}

/// Whether a worktree-relative path is archived: not under a cache or build directory, and not in a root `.venv`
/// installation.
fn is_archivable(relative: &Path) -> bool {
  let names: Vec<Option<&str>> =
    relative.components().map(|component| component.as_os_str().to_str()).collect();
  let directories = &names[..names.len() - 1];
  if directories.iter().flatten().any(|name| EXCLUDED_DIR_NAMES.contains(name)) {
    return false;
  }
  let root_venv = names.first().is_some_and(|name| *name == Some(paths::VENV_DIR_NAME));
  let config_file =
    names.len() == 2 && names.get(1).is_some_and(|name| *name == Some(paths::PYVENV_CFG_NAME));
  let installed_directory = names.len() >= 3
    && names
      .get(1)
      .and_then(|name| *name)
      .is_some_and(|name| VENV_INSTALL_DIR_NAMES.contains(&name));
  !(root_venv && (config_file || installed_directory))
}

/// Copy the listed files into `dest`. Sizes are summed and checked against `cap_bytes` before the first copy, so an
/// over-cap archive writes nothing. `dest` is created only when a file is copied.
fn copy_files(
  wt: &Path,
  listed: &[PathBuf],
  dest: &Path,
  cap_bytes: u64,
  thread_id: &str,
) -> anyhow::Result<()> {
  if listed.is_empty() {
    return Ok(());
  }
  // Each planned entry is a relative path and whether it is a symbolic link (copied as a link) or a regular file.
  let mut planned: Vec<(&PathBuf, bool)> = Vec::with_capacity(listed.len());
  let mut total: u64 = 0;
  for relative in listed {
    let source = wt.join(relative);
    let meta = fs::symlink_metadata(&source)
      .with_context(|| format!("stat {} for the worktree archive", source.display()))?;
    let file_type = meta.file_type();
    if file_type.is_symlink() {
      planned.push((relative, true));
    } else if file_type.is_file() {
      total += meta.len();
      planned.push((relative, false));
    } else {
      bail!("{} is neither a file nor a symbolic link; the worktree is kept", source.display());
    }
  }
  if total > cap_bytes {
    bail!(
      "worktree archive of {} is {total} bytes, over the {cap_bytes}-byte limit; the worktree is kept",
      wt.display()
    );
  }
  for (relative, is_link) in &planned {
    let source = wt.join(relative);
    let target = dest.join(relative);
    let parent = target.parent().context("archive target has a parent directory")?;
    fs::create_dir_all(parent).with_context(|| {
      format!("create {} for the worktree archive; the worktree is kept", parent.display())
    })?;
    if *is_link {
      let link = fs::read_link(&source)
        .with_context(|| format!("read link {} for the worktree archive", source.display()))?;
      if target.symlink_metadata().is_ok() {
        fs::remove_file(&target)
          .with_context(|| format!("replace {} in the worktree archive", target.display()))?;
      }
      std::os::unix::fs::symlink(&link, &target).with_context(|| {
        format!("link {} into the worktree archive; the worktree is kept", source.display())
      })?;
    } else {
      fs::copy(&source, &target).with_context(|| {
        format!("copy {} into the worktree archive; the worktree is kept", source.display())
      })?;
    }
  }
  tracing::info!(
    target: "charliebot_tasks",
    thread_id,
    path = %wt.display(),
    archive = %dest.display(),
    files = planned.len(),
    bytes = total,
    "worktree_archived"
  );
  Ok(())
}
