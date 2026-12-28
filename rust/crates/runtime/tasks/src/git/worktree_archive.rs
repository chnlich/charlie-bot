//! Archives a task worktree's uncommitted content into its run directory before the worktree is removed.
//!
//! A run can leave evidence in its worktree that no declared output names: a judgment, a review record, edits to
//! tracked files, a file under `.venv`, a nested repository. Removing the worktree deletes that evidence, so the
//! removal copies the untracked and ignored files into `<run dir>/worktree_archive/` under the same relative paths
//! and writes the tracked diff to `tracked.patch` there. A nested repository that holds a commit or a change on no
//! remote keeps the worktree instead of being deleted. The archive fails closed: an archive over
//! `WORKTREE_ARCHIVE_CAP_BYTES`, a failed check or a failed copy returns an error, and the caller keeps the worktree
//! as it is.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, anyhow, bail};

use super::process::{GitProcError, SUBPROCESS_GIT_READ_TIMEOUT_ASYNC, git_proc_bytes};
use charliebot_core::git::{GIT_DIR_NAME, TRACKED_PATCH_NAME, tracked_diff_args};
use charliebot_core::paths;

/// The directory under the run directory that holds one worktree's archived files.
pub(crate) const WORKTREE_ARCHIVE_DIR_NAME: &str = "worktree_archive";
/// The most bytes one worktree's archive may hold. An archive over this size keeps the worktree.
const WORKTREE_ARCHIVE_CAP_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Directory names that mark rebuildable caches or build output, at any depth. They are not archived.
const EXCLUDED_DIR_NAMES: [&str; 5] = [
  paths::UV_CACHE_DIR_NAME,
  paths::PIXI_CACHE_DIR_NAME,
  paths::PIXI_ENV_DIR_NAME,
  "target",
  "node_modules",
];
/// The entries of a root `.venv` that make up the installed environment, rebuilt from the lock. The rest of `.venv`
/// (for example evidence a run wrote there) is archived.
const VENV_INSTALL_DIR_NAMES: [&str; 5] = ["bin", "lib", "lib64", "include", "share"];

/// What the worktree listing found: the files to copy and the nested repositories to check.
struct Archivable {
  files: Vec<PathBuf>,
  nested: Vec<PathBuf>,
}

/// Archive the uncommitted content of the worktree at `wt_path` into `run_dir`: the untracked and ignored files
/// under their relative paths, the tracked diff as `tracked.patch`. Nothing is written when no file qualifies and
/// the tracked files are clean. An error means the archive is incomplete or the worktree holds work no remote has,
/// and the worktree must be kept.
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

/// What [`archive_worktree_files`] will do with the worktree at `wt_path`, for a report that goes out before the
/// removal. It writes the tracked diff into the archive under `run_dir` ([`keep_patch`]) when the tracked files have
/// changes, and returns its path; it copies no other file. An error is why the removal will keep the worktree. A copy that fails during the
/// removal itself is not foreseen.
pub(crate) async fn preview_worktree_archive(
  wt_path: &Path,
  run_dir: &Path,
  thread_id: &str,
) -> anyhow::Result<Option<PathBuf>> {
  let archivable = list_archivable(wt_path).await?;
  let patch = tracked_diff(wt_path).await?;
  refuse_nested_repository_work(wt_path, &archivable.nested, thread_id).await?;
  let wt = wt_path.to_path_buf();
  let dest = run_dir.join(WORKTREE_ARCHIVE_DIR_NAME);
  tokio::task::spawn_blocking(move || {
    plan_files(&wt, &archivable.files, patch.len(), WORKTREE_ARCHIVE_CAP_BYTES)?;
    if patch.is_empty() {
      return Ok(None);
    }
    fs::create_dir_all(&dest)
      .with_context(|| format!("create {} for the worktree archive", dest.display()))?;
    keep_patch(&dest, &patch).map(Some)
  })
  .await
  .expect("archive preview task completes")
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
  let archivable = list_archivable(wt_path).await?;
  let patch = tracked_diff(wt_path).await?;
  refuse_nested_repository_work(wt_path, &archivable.nested, thread_id).await?;
  let wt = wt_path.to_path_buf();
  let dest = archive_dir.to_path_buf();
  let thread = thread_id.to_string();
  tokio::task::spawn_blocking(move || {
    copy_files(&wt, &archivable.files, &patch, &dest, cap_bytes, &thread)
  })
  .await
  .expect("archive copy task completes")
}

/// The untracked and ignored files of the worktree that are archived, and the nested repositories that are checked,
/// all relative to it. Symbolic links are listed as links; a nested repository (listed with a trailing slash, or
/// recorded in the index as a gitlink) is its own tree: its files are not archived, and the check of [`refuse_nested_repository_work`] decides whether it keeps
/// the worktree.
async fn list_archivable(wt_path: &Path) -> anyhow::Result<Archivable> {
  let mut archivable = Archivable { files: Vec::new(), nested: Vec::new() };
  for args in [
    &["ls-files", "-z", "--others", "--exclude-standard"][..],
    &["ls-files", "-z", "--others", "--ignored", "--exclude-standard"][..],
  ] {
    let stdout = git_read(wt_path, args, "ls-files").await?;
    let stdout = String::from_utf8_lossy(&stdout);
    for entry in stdout.split('\0').filter(|entry| !entry.is_empty()) {
      if let Some(directory) = entry.strip_suffix('/') {
        let relative = PathBuf::from(directory);
        if is_searched_dir(&relative) {
          archivable.nested.push(relative);
        }
      } else {
        let relative = PathBuf::from(entry);
        if is_archivable(&relative) {
          archivable.files.push(relative);
        }
      }
    }
  }
  // A nested repository that the index records (a submodule, or a clone that `git add` took in) is in neither
  // listing above. An entry without `.git` is not checked out, and git run there would answer for the outer tree.
  let staged = git_read(wt_path, &["ls-files", "-z", "--stage"], "ls-files").await?;
  for entry in String::from_utf8_lossy(&staged).split('\0') {
    let Some((mode, path)) = entry.split_once('\t') else { continue };
    let relative = PathBuf::from(path);
    if mode.starts_with("160000 ")
      && is_searched_dir(&relative)
      && wt_path.join(&relative).join(GIT_DIR_NAME).exists()
    {
      archivable.nested.push(relative);
    }
  }
  Ok(archivable)
}

/// Run a read-class git command in `dir`, failing on a timeout, a spawn error or a non-zero exit.
async fn git_read(dir: &Path, args: &[&str], what: &str) -> anyhow::Result<Vec<u8>> {
  let proc = git_proc_bytes(dir, args, SUBPROCESS_GIT_READ_TIMEOUT_ASYNC).await.map_err(
    |error| match error {
      GitProcError::TimedOut => anyhow!("git {what} timed out in {}", dir.display()),
      GitProcError::Spawn(error) => {
        anyhow!("git {what} failed to spawn in {}: {error}", dir.display())
      }
    },
  )?;
  if proc.returncode != 0 {
    bail!(
      "git {what} failed in {}: {}",
      dir.display(),
      String::from_utf8_lossy(&proc.stderr).trim()
    );
  }
  Ok(proc.stdout)
}

/// The worktree's diff of tracked changes against HEAD, empty when the tracked files are clean.
async fn tracked_diff(wt_path: &Path) -> anyhow::Result<Vec<u8>> {
  git_read(wt_path, &tracked_diff_args(), "diff").await
}

/// Keep the worktree when a nested repository inside it holds a commit or a change that is on no remote: the
/// removal would delete work that no remote has. `nested` lists the repository directories in the archive's scope.
async fn refuse_nested_repository_work(
  wt_path: &Path,
  nested: &[PathBuf],
  thread_id: &str,
) -> anyhow::Result<()> {
  for relative in nested {
    let repo = wt_path.join(relative);
    let Some(reason) = nested_repository_work(&repo).await? else { continue };
    tracing::warn!(
      target: "charliebot_tasks",
      thread_id,
      path = %repo.display(),
      reason,
      "worktree_nested_repository_kept"
    );
    bail!("nested repository {} holds {reason}; the worktree is kept", repo.display());
  }
  Ok(())
}

/// What a nested repository holds that no remote has, as the reason that keeps the worktree: commits that no remote
/// holds, or changes (staged, unstaged or untracked) that no remote holds. `None` lets the removal go on. A failed
/// git probe is the error, which keeps the worktree too.
async fn nested_repository_work(repo: &Path) -> anyhow::Result<Option<&'static str>> {
  let unpushed =
    git_read(repo, &["rev-list", "--max-count=1", "--all", "--not", "--remotes"], "rev-list")
      .await?;
  if !unpushed.is_empty() {
    return Ok(Some("commits that are on no remote"));
  }
  let status =
    git_read(repo, &["status", "--porcelain", "--untracked-files=normal"], "status").await?;
  if !status.is_empty() {
    return Ok(Some("changes that are on no remote"));
  }
  Ok(None)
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

/// Whether a worktree-relative directory is searched for nested repositories: the archive's scope judged as if a
/// file sat inside it, so a repository rooted at a cache or build directory name is left alone too.
fn is_searched_dir(relative: &Path) -> bool {
  is_archivable(&relative.join("x"))
}

/// Write the diff into the archive and return its path. An earlier patch is never replaced or removed: a removal that
/// stopped midway leaves a tree whose diff is its own deletions. A diff that differs from `tracked.patch` goes to
/// `tracked.2.patch`, then `tracked.3.patch`.
fn keep_patch(dest: &Path, patch: &[u8]) -> anyhow::Result<PathBuf> {
  let mut target = dest.join(TRACKED_PATCH_NAME);
  let mut number = 1;
  loop {
    match fs::read(&target) {
      Ok(kept) if kept == patch => return Ok(target),
      Ok(_) => {
        number += 1;
        target = dest.join(TRACKED_PATCH_NAME).with_extension(format!("{number}.patch"));
      }
      Err(error) if error.kind() == ErrorKind::NotFound => break,
      Err(error) => {
        return Err(error)
          .with_context(|| format!("read {}; the worktree is kept", target.display()));
      }
    }
  }
  fs::write(&target, patch).with_context(|| {
    format!("write {} in the worktree archive; the worktree is kept", target.display())
  })?;
  Ok(target)
}

/// Each listed file with whether it is a symbolic link (copied as a link) or a regular file, and the archive's size
/// with the patch. An entry that is neither, and a size over `cap_bytes`, keep the worktree.
fn plan_files<'a>(
  wt: &Path,
  listed: &'a [PathBuf],
  patch_len: usize,
  cap_bytes: u64,
) -> anyhow::Result<(Vec<(&'a PathBuf, bool)>, u64)> {
  let mut planned = Vec::with_capacity(listed.len());
  let mut total = patch_len as u64;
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
  Ok((planned, total))
}

/// Copy the listed files into `dest` and keep the tracked diff ([`keep_patch`]). Sizes are summed and checked
/// against `cap_bytes` before the first write, so an over-cap archive writes nothing. `dest` is created only when
/// a file is copied or the diff is not empty.
fn copy_files(
  wt: &Path,
  listed: &[PathBuf],
  patch: &[u8],
  dest: &Path,
  cap_bytes: u64,
  thread_id: &str,
) -> anyhow::Result<()> {
  let (planned, total) = plan_files(wt, listed, patch.len(), cap_bytes)?;
  if listed.is_empty() && patch.is_empty() {
    return Ok(());
  }
  fs::create_dir_all(dest).with_context(|| {
    format!("create {} for the worktree archive; the worktree is kept", dest.display())
  })?;
  if !patch.is_empty() {
    keep_patch(dest, patch)?;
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
