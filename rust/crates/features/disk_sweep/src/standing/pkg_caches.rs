//! The `pkg_caches` class: the storage units of the uv and rattler package caches. A unit is a directory directly inside
//! a store group, such as `archive-v0` or `wheels-v5`. An environment that installed a unit's files links them, so a
//! unit holding any file with a second hard link stays. The environment stores (`environments-v2`, `cached-envs-v0`)
//! hold no unit and no candidate; their links only protect the units they point into.
//!
//! The class has no age line, so a unit a process is writing is selected too. The process check that runs before a
//! deletion must keep such a unit; selection does not look at processes.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use charliebot_core::paths;
use walkdir::WalkDir;

use super::age::{Scan, Step, TreeScan};
use super::roots::{expanded, root_is_present};
use super::types::{Candidate, ClassScan};
use super::{age, guards, keys};
use crate::config::{ClassConfig, ClassName};
use charliebot_core::deadline::Deadline;

const CLASS: ClassName = ClassName::PkgCaches;

/// The store groups whose directories are units, by exact name.
const STORE_GROUPS: [&str; 6] =
  ["archive-v0", "builds-v0", "git-v0", "pkgs", "conda-pypi-mapping", "repodata"];
/// The store groups named by a prefix and a version digit, such as `wheels-v5`.
const VERSIONED_GROUPS: [&str; 4] = ["wheels-v", "sdists-v", "simple-v", "interpreter-v"];
/// The environment stores: installed environments rather than caches.
const ENVIRONMENT_STORES: [&str; 2] = ["environments-v2", "cached-envs-v0"];

/// The candidates of the class: each unit with no file holding a second hard link, and no socket or named pipe, in
/// each root.
pub(super) fn select(
  settings: &ClassConfig,
  protected: &[PathBuf],
  deadline: &Deadline,
) -> Result<ClassScan> {
  let mut candidates = Vec::new();
  for root in keys::roots(CLASS, settings)? {
    let root = expanded(root);
    if !root_is_present(&root)? {
      continue;
    }
    let real_root = paths::realpath(&root);
    let mut groups = HashSet::new();
    let mut unit_set = HashSet::new();
    let mut linked = Vec::new();
    // An unreadable root fails the run; an unreadable directory below it only leaves its unit's scan unreadable.
    fs::read_dir(&root).with_context(|| format!("reading {}", root.display()))?;
    // The walk covers the environment stores as well: their links are what keep a unit.
    for entry in WalkDir::new(&root).min_depth(1).follow_links(false) {
      let Step::Read(entry) = age::walked(entry)? else {
        continue;
      };
      let path = entry.path();
      if entry.file_type().is_file() {
        if let Step::Read(metadata) = age::own_metadata(&entry)?
          && metadata.nlink() > 1
        {
          linked.push(path.to_path_buf());
        }
        continue;
      }
      if !entry.file_type().is_dir() {
        continue;
      }
      if path.parent().is_some_and(|parent| groups.contains(parent)) {
        unit_set.insert(path.to_path_buf());
      }
      if is_group(entry.file_name()) && !in_environment_store(&root, path) {
        groups.insert(path.to_path_buf());
      }
    }

    let mut kept: HashSet<&Path> = HashSet::new();
    for file in &linked {
      kept.extend(file.ancestors().filter(|ancestor| unit_set.contains(*ancestor)));
    }
    let mut units: Vec<&Path> = unit_set.iter().map(PathBuf::as_path).collect();
    units.sort();
    for unit in units {
      if deadline.expired() {
        return Ok(ClassScan { candidates, kept: Vec::new(), skipped: Vec::new(), expired: true });
      }
      if kept.contains(unit) {
        continue;
      }
      let own = guards::check_entry(&real_root, unit, protected, None)?;
      let Scan::Tree(scan) = TreeScan::of(&own)? else {
        continue;
      };
      if scan.has_ipc_entry() {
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

/// Whether a directory name is a store group. A name that is not UTF-8 is none of the known groups.
fn is_group(name: &OsStr) -> bool {
  let Some(name) = name.to_str() else {
    return false;
  };
  STORE_GROUPS.contains(&name)
    || VERSIONED_GROUPS.iter().any(|prefix| {
      name
        .strip_prefix(prefix)
        .is_some_and(|version| version.starts_with(|digit: char| digit.is_ascii_digit()))
    })
}

/// Whether `path` lies inside an environment store under `root`.
fn in_environment_store(root: &Path, path: &Path) -> bool {
  path.strip_prefix(root).is_ok_and(|inside| {
    inside
      .components()
      .any(|part| ENVIRONMENT_STORES.iter().any(|store| part.as_os_str() == OsStr::new(*store)))
  })
}
