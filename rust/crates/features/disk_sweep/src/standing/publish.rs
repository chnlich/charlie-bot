//! The `publish` class: the children of the public publish roots, less the index page at each root. The index page is
//! refused by name, whatever it is (file, link or directory), at selection and again before a delete. An `index.html`
//! deeper in a tree does not protect the tree. An entry that `disk_sweep.reference_command` names is kept.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};

use super::roots::Child;
use super::types::ClassScan;
use super::{Guard, Kept, guards};
use crate::config::ClassName;
use crate::mention_index::MentionIndex;
use crate::realpath_memo::RealpathMemo;
use crate::references;

/// The file name of the index page at a publish root.
const ROOT_INDEX_NAME: &str = "index.html";

/// Whether the class admits `child`: every entry but the root's index page.
pub(super) fn admits(child: &Child) -> bool {
  !is_root_index(&child.path)
}

/// The two-way protected check of `guards::check_entry`, which also refuses the root's index page.
pub(super) fn check_entry<'a>(
  real_root: &Path,
  entry: &Path,
  protected: impl IntoIterator<Item = &'a PathBuf>,
  parents: Option<&RealpathMemo>,
) -> Result<PathBuf> {
  let own = guards::check_entry(real_root, entry, protected, parents)?;
  if is_root_index(&own) {
    bail!("standing class entry {} is the index page of its publish root", entry.display());
  }
  Ok(own)
}

/// Moves each candidate that a record of `command` names to the kept rows, whose record is the command.
pub(super) fn keep_externally_named(command: &str, scan: &mut ClassScan) -> Result<()> {
  let records = MentionIndex::new(references::load(command)?);
  let (named, free): (Vec<_>, Vec<_>) =
    std::mem::take(&mut scan.candidates).into_iter().partition(|candidate| {
      records.first_naming(&references::path_forms(&candidate.path)).is_some()
    });
  scan.candidates = free;
  scan.kept.extend(named.iter().map(|candidate| {
    Kept::of(ClassName::Publish, &candidate.path, Guard::Reference, Path::new(command))
  }));
  Ok(())
}

fn is_root_index(path: &Path) -> bool {
  path.file_name() == Some(OsStr::new(ROOT_INDEX_NAME))
}
