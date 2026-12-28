//! The `scripts_rebuildable` class: directories under its roots that the code can prove it rebuilds. Each marker in the
//! class's `markers` list is one proof. A directory holding a `pyvenv.cfg` file is a Python environment. A directory
//! holding a `.git` directory is a clone, and it is a candidate only when `clean_clone` holds. A name alone selects
//! nothing: `__pycache__`, `build` and `*copy*` directories stay unless a proof holds.
//!
//! The candidate is the directory that holds the marker, at any depth under the root, so a project keeps its source
//! while its environment goes. The age is the whole tree's, as for every class.

use std::collections::HashMap;
use std::fs::{self, Metadata};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use charliebot_core::git::{GIT_DIR_NAME, GIT_DIR_OPTION, HEADS_REF_PREFIX};
use charliebot_core::paths;
use walkdir::WalkDir;

use super::age::{Scan, Step, TreeScan};
use super::deadline::Deadline;
use super::observed;
use super::roots::{expanded, root_is_present};
use super::types::{Candidate, ClassScan, Inputs};
use super::{age, guards, keys};
use crate::config::{ClassConfig, ClassName, Marker};
use crate::git::{decode_error, run_git};

/// The candidates of the class: each marked directory whose guards pass, whose tree is unchanged past the age line,
/// and which is not a clone that git cannot prove rebuildable.
pub(super) fn select(
  settings: &ClassConfig,
  protected: &[PathBuf],
  inputs: &Inputs,
  deadline: &Deadline,
) -> Result<ClassScan> {
  let class = ClassName::ScriptsRebuildable;
  let markers = keys::markers(class, settings)?;
  let unchanged_hours = keys::unchanged_hours(class, settings)?;
  let mut candidates = Vec::new();
  for root in keys::roots(class, settings)? {
    let root = expanded(root);
    if !root_is_present(&root)? {
      continue;
    }
    let real_root = paths::realpath(&root);
    for marked in marked_dirs(&root, markers)? {
      if deadline.expired() {
        return Ok(ClassScan { candidates, kept: Vec::new(), skipped: Vec::new(), expired: true });
      }
      let own = guards::check_entry(&real_root, &marked.path, protected, None)?;
      let Scan::Tree(scan) = TreeScan::of(&own)? else {
        continue;
      };
      if scan.has_ipc_entry()
        || !age::unchanged_longer_than(inputs.now, unchanged_hours, scan.newest_nanos)
      {
        continue;
      }
      if marked.git && !clean_clone(&own)? {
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

/// A directory that holds a marker. `git` says it holds a `.git` directory, which `clean_clone` must still prove.
struct Marked {
  path: PathBuf,
  git: bool,
}

/// The directories under `root` that hold one of `markers`, in walk order. A directory with a `pyvenv.cfg` is one
/// environment, so the walk does not look inside it. A `.git` directory is not searched, but a clone's working tree is,
/// so an environment inside a clone is still found.
fn marked_dirs(root: &Path, markers: &[Marker]) -> Result<Vec<Marked>> {
  let venv = markers.contains(&Marker::PyvenvCfg);
  let git = markers.contains(&Marker::Git);
  let mut found = Vec::new();
  // An unreadable root fails the run; an unreadable directory below it is passed over.
  fs::read_dir(root).with_context(|| format!("reading {}", root.display()))?;
  let mut walk = WalkDir::new(root).min_depth(1).follow_links(false).into_iter();
  while let Some(entry) = walk.next() {
    let Step::Read(entry) = age::walked(entry)? else {
      continue;
    };
    if !entry.file_type().is_dir() {
      continue;
    }
    if entry.file_name() == GIT_DIR_NAME {
      walk.skip_current_dir();
      continue;
    }
    let path = entry.path();
    let is_env = venv && holds(&path.join(paths::PYVENV_CFG_NAME), Metadata::is_file)?;
    let is_clone = git && holds(&path.join(GIT_DIR_NAME), Metadata::is_dir)?;
    if is_env || is_clone {
      found.push(Marked { path: path.to_path_buf(), git: is_clone });
    }
    if is_env {
      walk.skip_current_dir();
    }
  }
  Ok(found)
}

/// Whether `path` exists as the kind of entry `is_wanted` names. An absent path holds nothing, and any other read
/// failure but a refused one, under which no marker is seen, fails the run. A symbolic link is judged by its own metadata, so a link is never a marker.
fn holds(path: &Path, is_wanted: fn(&Metadata) -> bool) -> Result<bool> {
  match fs::symlink_metadata(path) {
    Ok(metadata) => Ok(is_wanted(&metadata)),
    Err(error) if error.kind() == ErrorKind::NotFound || age::is_unreadable(&error) => Ok(false),
    Err(error) => Err(error).with_context(|| format!("inspecting {}", path.display())),
  }
}

/// Whether git proves the clone at `repo` rebuildable from its remote: nothing uncommitted, untracked or ignored, no
/// stash, a checked-out branch, every local branch at the commit of its remote-tracking branch, and no commit of any ref
/// outside the remote-tracking branches. Ignored entries count, because git cannot restore them. A `repo` whose `.git`
/// is gone is not a clone to prove, so it is not a candidate.
pub(super) fn clean_clone(repo: &Path) -> Result<bool> {
  if !observed::present(&repo.join(GIT_DIR_NAME))? {
    return Ok(false);
  }
  if !git_stdout(repo, &["status", "--porcelain", "--ignored", "--untracked-files=all"])?.is_empty()
  {
    return Ok(false);
  }
  if !git_stdout(repo, &["stash", "list"])?.is_empty() {
    return Ok(false);
  }
  if !on_a_branch(repo)? {
    return Ok(false);
  }
  // Tags and the detached HEADs of linked worktrees hold commits that no branch names.
  if !git_stdout(repo, &["rev-list", "--max-count=1", "--all", "--not", "--remotes"])?.is_empty() {
    return Ok(false);
  }
  let remote_names = git_stdout(repo, &["remote"])?;
  let remotes = remote_branches(repo)?;
  let heads = git_stdout(
    repo,
    &["for-each-ref", "--format=%(refname) %(objectname) %(upstream)", "refs/heads"],
  )?;
  for line in heads.lines() {
    let mut fields = line.splitn(3, ' ');
    let (Some(name), Some(sha), Some(upstream)) = (fields.next(), fields.next(), fields.next())
    else {
      bail!("unexpected branch line in {}: {line}", repo.display());
    };
    let pushed = if upstream.is_empty() {
      same_name_matches(name, sha, &remote_names, &remotes)?
    } else {
      remotes.get(upstream).map(String::as_str) == Some(sha)
    };
    if !pushed {
      return Ok(false);
    }
  }
  Ok(true)
}

/// Whether the local branch `refname`, which has no upstream, is on a remote: at least one remote has a tracking branch
/// of the same name, and every such branch is at `sha`.
fn same_name_matches(
  refname: &str,
  sha: &str,
  remote_names: &str,
  remotes: &HashMap<String, String>,
) -> Result<bool> {
  let branch = refname
    .strip_prefix(HEADS_REF_PREFIX)
    .with_context(|| format!("unexpected local branch name: {refname}"))?;
  let mut tracked = remote_names
    .lines()
    .filter_map(|remote| remotes.get(&format!("refs/remotes/{remote}/{branch}")))
    .peekable();
  Ok(tracked.peek().is_some() && tracked.all(|commit| commit == sha))
}

/// Whether `HEAD` names a branch. `symbolic-ref -q` exits 1 for a detached HEAD, and prints nothing.
fn on_a_branch(repo: &Path) -> Result<bool> {
  let output = run_git(repo, &pinned(&["symbolic-ref", "-q", "HEAD"]), None)?;
  match output.status.code() {
    Some(0) => Ok(true),
    Some(1) => Ok(false),
    _ => bail!("git symbolic-ref failed in {}: {}", repo.display(), decode_error(&output.stderr)),
  }
}

/// The remote-tracking branches of `repo`, by full name, each with the commit it names.
fn remote_branches(repo: &Path) -> Result<HashMap<String, String>> {
  let mut branches = HashMap::new();
  let listing =
    git_stdout(repo, &["for-each-ref", "--format=%(refname) %(objectname)", "refs/remotes"])?;
  for line in listing.lines() {
    let Some((name, sha)) = line.split_once(' ') else {
      bail!("unexpected remote branch line in {}: {line}", repo.display());
    };
    branches.insert(name.to_string(), sha.to_string());
  }
  Ok(branches)
}

/// The arguments of a git command in a clone, with the clone's own `.git` named. Git then fails when `.git` is gone,
/// instead of reading an enclosing repository.
fn pinned<'a>(arguments: &[&'a str]) -> Vec<&'a str> {
  [GIT_DIR_OPTION, GIT_DIR_NAME].into_iter().chain(arguments.iter().copied()).collect()
}

/// The standard output of a git command that must succeed in `repo`.
fn git_stdout(repo: &Path, arguments: &[&str]) -> Result<String> {
  let output = run_git(repo, &pinned(arguments), None)?;
  if !output.status.success() {
    bail!(
      "git {} failed in {}: {}",
      arguments.join(" "),
      repo.display(),
      decode_error(&output.stderr)
    );
  }
  String::from_utf8(output.stdout).with_context(|| {
    format!("git {} printed non-UTF-8 output in {}", arguments.join(" "), repo.display())
  })
}
