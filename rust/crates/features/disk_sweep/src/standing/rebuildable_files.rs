//! The `rebuildable` class: files that a tool rebuilds, each idle for the class's age in days. Three kinds are
//! selected. A pixi environment (`.pixi` beside its `pixi.lock`) or a build output (`build`, `.zig-cache`) under a
//! root, when git ignores it and no tracked file lies in it. An unlinked entry of the uv cache (see
//! `unlinked_uv_entries`). A headless Chrome profile directory under the Chrome cache. No candidate is a git-tracked
//! file, and a path a live process holds is kept by the delete stage. A uv cache whose lock a process holds is skipped
//! for the run: each holder is kept and named, and the delete stage takes the lock.

use std::collections::HashSet;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use charliebot_core::git::GIT_DIR_NAME;
use charliebot_core::{paths, proc_identity};
use chrono::{DateTime, Utc};
use walkdir::WalkDir;

use super::age::{self, Scan, Step, TreeScan};
use super::kept::{Guard, Kept};
use super::roots::{Vanished, children_of, expanded, root_is_present};
use super::types::{Candidate, ClassScan, Inputs, SkippedRoot};
use super::{guards, keys, uv_lock};
use crate::config::{ClassConfig, ClassName};
use crate::git::{decode_error, run_git};
use charliebot_core::deadline::Deadline;

const PIXI_LOCK_NAME: &str = "pixi.lock";
/// The build output directory names a root's workspace trees hold.
const BUILD_DIR_NAMES: [&str; 2] = ["build", ".zig-cache"];
/// How deep under a root a pixi environment or a build output is looked for: the root's children are depth 1.
const MAX_DEPTH: usize = 3;
/// The uv cache directories no file under which is a candidate: the environment stores, whose files environments link,
/// and the git database cache, whose bare repositories and checkouts are removed as a whole or not at all.
const UV_SKIPPED_DIRS: [&str; 3] = ["environments-v2", "cached-envs-v0", "git-v0"];
/// The uv cache directory of unpacked wheels and cached environments. The entries of `environments-v2` and of the wheel
/// index are symbolic links to its children, so a child that a link reaches is in use although each of its files may
/// have one hard link: taking one, such as an environment's `pyvenv.cfg`, breaks every `uvx` and `uv run --with` that
/// uses it. A child is therefore a candidate only as a whole.
const UV_ARCHIVE_DIR: &str = "archive-v0";
/// The files a uv cache keeps at its root: uv's lock, cargo's cache tag and git's ignore file. None is a cache file.
const UV_ROOT_FILE_NAMES: [&str; 3] = [uv_lock::LOCK_FILE_NAME, "CACHEDIR.TAG", ".gitignore"];

/// The candidates of `rebuildable`: the pixi and build trees under its roots, the unlinked uv cache entries, and the Chrome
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
  let mut skipped = Vec::new();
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
        return Ok(ClassScan { candidates, kept, skipped, expired: true });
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
      let entries = unlinked_uv_entries(&uv_root)?;
      if entries.is_none() {
        skipped.push(SkippedRoot {
          root: real_uv_root.clone(),
          reason: "an entry of the cache is unreadable, so a link into an entry may be unseen"
            .to_string(),
        });
      }
      for path in entries.unwrap_or_default() {
        if deadline.expired() {
          return Ok(ClassScan { candidates, kept, skipped, expired: true });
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
        return Ok(ClassScan { candidates, kept, skipped, expired: true });
      }
      let own = guards::check_entry(&real_chrome_root, &child.path, protected, None)?;
      candidates.extend(aged(own, &real_chrome_root, hours, inputs.now)?);
    }
  }
  Ok(ClassScan { candidates, kept, skipped, expired: false })
}

/// The `cmdline` file of process `pid`, which names the process that holds a uv cache's lock.
fn cmdline_of(pid: u32) -> PathBuf {
  proc_identity::process_dir(pid).join(proc_identity::CMDLINE_FIELD)
}

/// Collects the pixi environments and build outputs under `dir` that git ignores and that hold no tracked file. A
/// candidate is not descended into; any other directory is, up to `MAX_DEPTH`.
fn trees(dir: &Path, depth: usize, found: &mut Vec<PathBuf>) -> Result<()> {
  let children = match children_of(dir, Vanished::Skip) {
    Ok(Some(children)) => children,
    Ok(None) => return Ok(()),
    // Below the root (depth 1), an unreadable directory is passed over: nothing in it can be judged.
    Err(error)
      if depth > 1 && error.downcast_ref::<io::Error>().is_some_and(age::is_unreadable) =>
    {
      return Ok(());
    }
    Err(error) => return Err(error),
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

/// What no environment links under the uv cache `root`. Outside `UV_ARCHIVE_DIR`, a file with one hard link; the
/// directories in `UV_SKIPPED_DIRS` give none, and the root files in `UV_ROOT_FILE_NAMES` are never candidates:
/// removing uv's lock would let a later `uv` lock a different file. Of `UV_ARCHIVE_DIR`, each child that no symbolic
/// link in the cache reaches from outside that child, and that holds no file with a second hard link. `None` when the
/// walk is refused an entry: an unseen link may reach an archive child, so nothing of the cache is proved unlinked.
fn unlinked_uv_entries(root: &Path) -> Result<Option<Vec<PathBuf>>> {
  let archive = root.join(UV_ARCHIVE_DIR);
  let real_archive = paths::realpath(&archive);
  let mut reached: HashSet<OsString> = HashSet::new();
  let mut found = Vec::new();
  for entry in WalkDir::new(root).min_depth(1) {
    let entry = match age::walked(entry)? {
      Step::Read(entry) => entry,
      Step::Gone => continue,
      Step::Unreadable => return Ok(None),
    };
    if entry.path_is_symlink() {
      let target = match fs::canonicalize(entry.path()) {
        Ok(target) => target,
        Err(error) if error.kind() == ErrorKind::NotFound => continue,
        Err(error) if age::is_unreadable(&error) => return Ok(None),
        Err(error) => {
          return Err(error).with_context(|| format!("resolving {}", entry.path().display()));
        }
      };
      let child = first_name_under(&target, &real_archive);
      // A link between two files of one child, such as an environment's `lib64`, does not put the child in use.
      if child != first_name_under(entry.path(), &archive) {
        reached.extend(child);
      }
      continue;
    }
    let Some(top) = first_name_under(entry.path(), root) else {
      continue;
    };
    let is_root_file =
      entry.depth() == 1 && top.to_str().is_some_and(|name| UV_ROOT_FILE_NAMES.contains(&name));
    let is_skipped = top.to_str().is_some_and(|name| UV_SKIPPED_DIRS.contains(&name));
    if !entry.file_type().is_file() || is_root_file || is_skipped || top == UV_ARCHIVE_DIR {
      continue;
    }
    if matches!(uv_lock::has_second_link(entry.path())?, Step::Read(false)) {
      found.push(entry.into_path());
    }
  }
  let children = children_of(&archive, Vanished::Skip)?.unwrap_or_default();
  for child in children {
    let in_use = child.path.file_name().is_some_and(|name| reached.contains(name));
    if !in_use
      && !child.metadata.is_symlink()
      && matches!(uv_lock::has_second_link(&child.path)?, Step::Read(false))
    {
      found.push(child.path);
    }
  }
  Ok(Some(found))
}

/// The name of the entry of `dir` that `path` is or lies in, or `None` when `path` is not below `dir`.
fn first_name_under(path: &Path, dir: &Path) -> Option<OsString> {
  path.strip_prefix(dir).ok()?.components().next().map(|part| part.as_os_str().to_owned())
}

/// The candidate `own` is when its tree holds no socket or named pipe and is unchanged for `hours` at `now`. A tree that
/// changed under its scan or cannot be read has no settled age, so it is not a candidate.
fn aged(own: PathBuf, root: &Path, hours: u64, now: DateTime<Utc>) -> Result<Option<Candidate>> {
  let Scan::Tree(scan) = TreeScan::of(&own)? else {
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
