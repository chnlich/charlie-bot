//! The `rebuildable` class: files that a tool rebuilds, each idle for the class's age in days. Three kinds are
//! selected. A pixi environment (`.pixi` beside its `pixi.lock`) or a build output (`build`, `.zig-cache`) under a
//! root, when git ignores it and no tracked file lies in it. An unlinked file of the uv cache, which no environment
//! links: its link count is one, it lies outside the environment stores and the git database cache, and it is not a
//! root file of the cache. A headless Chrome profile directory under the Chrome cache. No candidate is a git-tracked
//! file, and a path a live process holds is kept by the delete stage. A uv cache whose lock a process holds is skipped
//! for the run: each holder is kept and named, and the delete stage takes the lock.

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use charliebot_core::git::GIT_DIR_NAME;
use charliebot_core::{paths, proc_identity};
use chrono::{DateTime, Utc};
use walkdir::WalkDir;

use super::age::{self, TreeScan};
use super::deadline::Deadline;
use super::kept::{Guard, Kept};
use super::roots::{Vanished, children_of, expanded, root_is_present};
use super::types::{Candidate, ClassScan, Inputs};
use super::{guards, keys, uv_lock};
use crate::config::{ClassConfig, ClassName};
use crate::git::{decode_error, run_git};

const PIXI_LOCK_NAME: &str = "pixi.lock";
/// The build output directory names a root's workspace trees hold.
const BUILD_DIR_NAMES: [&str; 2] = ["build", ".zig-cache"];
/// How deep under a root a pixi environment or a build output is looked for: the root's children are depth 1.
const MAX_DEPTH: usize = 3;
/// The uv cache directories no file under which is a candidate: the environment stores, whose files environments link,
/// and the git database cache, whose bare repositories and checkouts are removed as a whole or not at all.
const UV_SKIPPED_DIRS: [&str; 3] = ["environments-v2", "cached-envs-v0", "git-v0"];
/// The files a uv cache keeps at its root: uv's lock, cargo's cache tag and git's ignore file. None is a cache file.
const UV_ROOT_FILE_NAMES: [&str; 3] = [uv_lock::LOCK_FILE_NAME, "CACHEDIR.TAG", ".gitignore"];

/// The candidates of `rebuildable`: the pixi and build trees under its roots, the unlinked uv cache files, and the Chrome
/// profile directories. Each must be idle for the class's age. The deadline is checked before each candidate.
pub(super) fn select(
  settings: &ClassConfig,
  protected: &[PathBuf],
  inputs: &Inputs,
  deadline: &Deadline,
) -> Result<ClassScan> {
  let class = ClassName::Rebuildable;
  let hours = keys::idle_hours(class, settings)?;
  let mut candidates = Vec::new();
  let mut kept = Vec::new();
  for configured in keys::roots(class, settings)? {
    let root = expanded(configured);
    if !root_is_present(&root)? {
      continue;
    }
    let real_root = paths::realpath(&root);
    let mut found = Vec::new();
    trees(&root, 1, &mut found)?;
    for path in found {
      if deadline.expired() {
        return Ok(ClassScan { candidates, kept, skipped: Vec::new(), expired: true });
      }
      let own = guards::check_entry(&real_root, &path, protected, None)?;
      candidates.extend(aged(own, &real_root, hours, inputs.now)?);
    }
  }
  let uv_root = expanded(keys::uv_cache(class, settings)?);
  if root_is_present(&uv_root)? {
    let real_uv_root = paths::realpath(&uv_root);
    // A process holds the cache's lock for as long as it runs, so the cache is not waited for: each holder is kept and
    // named, and no file of the cache is a candidate.
    let holders = uv_lock::holders(&real_uv_root)?;
    if holders.is_empty() {
      for path in unlinked_uv_files(&uv_root)? {
        if deadline.expired() {
          return Ok(ClassScan { candidates, kept, skipped: Vec::new(), expired: true });
        }
        let own = guards::check_entry(&real_uv_root, &path, protected, None)?;
        candidates.extend(
          aged(own, &real_uv_root, hours, inputs.now)?
            .map(|candidate| Candidate { uv_cache: Some(real_uv_root.clone()), ..candidate }),
        );
      }
    } else {
      kept.extend(
        holders
          .into_iter()
          .map(|pid| Kept::of(class, &real_uv_root, Guard::Lock, &cmdline_of(pid))),
      );
    }
  }
  let chrome_root = expanded(keys::chrome_cache(class, settings)?);
  if let Some(children) = children_of(&chrome_root, Vanished::Skip)? {
    let real_chrome_root = paths::realpath(&chrome_root);
    for child in children.into_iter().filter(|child| child.metadata.is_dir()) {
      if deadline.expired() {
        return Ok(ClassScan { candidates, kept, skipped: Vec::new(), expired: true });
      }
      let own = guards::check_entry(&real_chrome_root, &child.path, protected, None)?;
      candidates.extend(aged(own, &real_chrome_root, hours, inputs.now)?);
    }
  }
  Ok(ClassScan { candidates, kept, skipped: Vec::new(), expired: false })
}

/// The `cmdline` file of process `pid`, which names the process that holds a uv cache's lock.
fn cmdline_of(pid: u32) -> PathBuf {
  proc_identity::process_dir(pid).join(proc_identity::CMDLINE_FIELD)
}

/// Collects the pixi environments and build outputs under `dir` that git ignores and that hold no tracked file. A
/// candidate is not descended into; any other directory is, up to `MAX_DEPTH`.
fn trees(dir: &Path, depth: usize, found: &mut Vec<PathBuf>) -> Result<()> {
  let Some(children) = children_of(dir, Vanished::Skip)? else {
    return Ok(());
  };
  for child in children.into_iter().filter(|child| child.metadata.is_dir()) {
    let Some(name) = child.path.file_name().and_then(|name| name.to_str()) else {
      continue;
    };
    if name == GIT_DIR_NAME {
      continue;
    }
    let named = (name == paths::PIXI_ENV_DIR_NAME && dir.join(PIXI_LOCK_NAME).is_file())
      || BUILD_DIR_NAMES.contains(&name);
    if named && git_ignored_untracked(dir, name)? {
      found.push(child.path);
      continue;
    }
    if depth < MAX_DEPTH {
      trees(&child.path, depth + 1, found)?;
    }
  }
  Ok(())
}

/// Whether `name` in `dir` is git-ignored and holds no tracked file. A `dir` outside a repository fails the run, since a
/// candidate has to be judged by git.
fn git_ignored_untracked(dir: &Path, name: &str) -> Result<bool> {
  let ignored = run_git(dir, &["check-ignore", "-q", "--", name], None)?;
  match ignored.status.code() {
    Some(0) => {}
    Some(1) => return Ok(false),
    _ => bail!(
      "git check-ignore {name} in {} failed: {}",
      dir.display(),
      decode_error(&ignored.stderr)
    ),
  }
  let tracked = run_git(dir, &["ls-files", "--", name], None)?;
  if !tracked.status.success() {
    bail!("git ls-files {name} in {} failed: {}", dir.display(), decode_error(&tracked.stderr));
  }
  Ok(tracked.stdout.is_empty())
}

/// The files under the uv cache `root` that no environment links, found by their link count of one. The directories in
/// `UV_SKIPPED_DIRS` are not walked, and the root files in `UV_ROOT_FILE_NAMES` are never candidates: removing uv's
/// lock would let a later `uv` lock a different file. Symbolic links are not followed.
fn unlinked_uv_files(root: &Path) -> Result<Vec<PathBuf>> {
  let mut files = Vec::new();
  let walk = WalkDir::new(root).min_depth(1).into_iter().filter_entry(|entry| {
    !(entry.depth() == 1
      && entry.file_type().is_dir()
      && entry.file_name().to_str().is_some_and(|name| UV_SKIPPED_DIRS.contains(&name)))
  });
  for entry in walk {
    let Some(entry) = age::walked(entry)? else {
      continue;
    };
    let is_root_file = entry.depth() == 1
      && entry.file_name().to_str().is_some_and(|name| UV_ROOT_FILE_NAMES.contains(&name));
    if !entry.file_type().is_file() || is_root_file {
      continue;
    }
    let Some(metadata) = age::own_metadata(&entry)? else {
      continue;
    };
    if metadata.nlink() == 1 {
      files.push(entry.into_path());
    }
  }
  Ok(files)
}

/// The candidate `own` is when its tree holds no socket or named pipe and is unchanged for `hours` at `now`. A tree that
/// changed under its scan has no settled age, so it is not a candidate.
fn aged(own: PathBuf, root: &Path, hours: u64, now: DateTime<Utc>) -> Result<Option<Candidate>> {
  let Some(scan) = TreeScan::of(&own)? else {
    return Ok(None);
  };
  if scan.has_ipc_entry() || !age::unchanged_longer_than(now, hours, scan.newest_nanos) {
    return Ok(None);
  }
  Ok(Some(Candidate {
    path: own,
    bytes: scan.bytes,
    root: root.to_path_buf(),
    uv_cache: None,
    devin_session: None,
  }))
}
