//! The memory store's git history in a snapshot. restic reads `.git/objects` before `.git/refs`, so a git command
//! that writes while the snapshot runs can leave a ref in it that points at an object it missed. The backup reads
//! what git can change around each snapshot and takes the snapshot again when it moved.

use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use anyhow::Context;
use charliebot_core::git::{self, GIT_DIR_NAME};
use charliebot_core::home::MEMORY_DIR_NAME;

/// How many snapshots a run takes before it reports that the store never held still.
const ATTEMPTS: usize = 3;

/// The store's HEAD, refs, index and pack names; `None` for a home without a store history. New loose objects alone
/// do not show here, and need no new snapshot: nothing in it points at them.
pub(super) fn state(home: &Path) -> anyhow::Result<Option<Vec<u8>>> {
  let store = home.join(MEMORY_DIR_NAME);
  let git_dir = store.join(GIT_DIR_NAME);
  if !git_dir.is_dir() {
    return Ok(None);
  }
  let args = ["for-each-ref", "--format=%(refname) %(objectname)"];
  let refs = git::output(&store, &args, &[])
    .with_context(|| format!("reading the refs of {}", store.display()))?;
  anyhow::ensure!(
    refs.status.success(),
    "git for-each-ref in {} failed: {}",
    store.display(),
    String::from_utf8_lossy(&refs.stderr).trim_end()
  );
  let mut state = refs.stdout;
  // HEAD is no entry of for-each-ref; its file names the branch, or the commit when detached.
  state.extend(fs::read(git_dir.join("HEAD")).context("reading the memory store's HEAD")?);
  // A store with no `add` yet has no index, and one never packed may have no pack directory.
  state.extend(fs::read(git_dir.join("index")).unwrap_or_default());
  let mut packs = match fs::read_dir(git_dir.join("objects").join("pack")) {
    Ok(entries) => entries
      .map(|entry| entry.map(|entry| entry.file_name().into_encoded_bytes()))
      .collect::<Result<Vec<_>, _>>()?,
    Err(error) if error.kind() == ErrorKind::NotFound => Vec::new(),
    Err(error) => return Err(error).context("listing the memory store's packs"),
  };
  packs.sort();
  state.extend(packs.concat());
  Ok(Some(state))
}

/// Runs `snapshot` until `state` reads the same before and after it, at most [`ATTEMPTS`] times. `false` when the
/// state moved during every attempt.
pub(super) fn until_still<S: PartialEq>(
  mut state: impl FnMut() -> anyhow::Result<S>,
  mut snapshot: impl FnMut() -> anyhow::Result<()>,
) -> anyhow::Result<bool> {
  let mut before = state()?;
  for _ in 0..ATTEMPTS {
    snapshot()?;
    let after = state()?;
    if after == before {
      return Ok(true);
    }
    before = after;
  }
  Ok(false)
}
