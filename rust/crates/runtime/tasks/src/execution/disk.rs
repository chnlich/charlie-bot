//! Disk headroom for a launch: the free space of a path, and whether an error is an out-of-space failure.

use anyhow::{Context, anyhow};
use charliebot_core::config::CharlieBotConfig;
use charliebot_store::{StoreError, StoreResult};
use std::collections::HashSet;
use std::error::Error;
use std::path::Path;

/// Each start reserves 0.5 GiB, for every run kind. The live figures behind the size are 0.27 GiB for one `git reset`,
/// 0.23 GiB for a fresh clone and about 0.1 GiB per worktree; the reserve is the larger of these with room to spare.
const WORKER_RUN_START_RESERVE_GIB: f64 = 0.5;

/// Whether an error or one of its sources reports ENOSPC or EDQUOT. The store flattens filesystem errors into its
/// message text (`StoreError::Failure`), so a message that carries the errno's `(os error N)` suffix counts too.
pub fn is_out_of_space_error(error: &(dyn Error + 'static)) -> bool {
  let out_of_space_suffixes = [format!("(os error {})", libc::ENOSPC), format!("(os error {})", libc::EDQUOT)];
  let mut current = Some(error);
  let mut seen = HashSet::new();
  while let Some(error) = current {
    let identity = error as *const dyn Error as *const () as usize;
    if !seen.insert(identity) {
      return false;
    }
    if error
      .downcast_ref::<std::io::Error>()
      .and_then(std::io::Error::raw_os_error)
      .is_some_and(|errno| errno == libc::ENOSPC || errno == libc::EDQUOT)
    {
      return true;
    }
    let message = error.to_string();
    if out_of_space_suffixes.iter().any(|suffix| message.contains(suffix.as_str())) {
      return true;
    }
    current = error.source();
  }
  false
}

/// Free GiB on the filesystem containing `path`, probing its nearest existing ancestor.
pub fn free_disk_gib(path: &Path) -> anyhow::Result<f64> {
  let probe = nearest_existing_ancestor(path)?;
  let stat = nix::sys::statvfs::statvfs(probe.as_os_str())
    .with_context(|| format!("reading disk space at {}", probe.display()))?;
  Ok(free_disk_gib_from_statvfs(stat.blocks_available(), stat.fragment_size()))
}

/// What the headroom check refuses: the free GiB of the first path that lacks room, and the free GiB one start needs there.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct DiskShortfall {
  pub(super) free_gib: f64,
  pub(super) needed_gib: f64,
}

/// The worker launch's free-space check for the data and worktree filesystems, which the launch, the held-run pass, its
/// wait report and each held run's read all take. `unseen_starts` counts the starts in flight; the candidate start also
/// reserves its measured early use.
pub(super) fn disk_headroom_shortfall(
  cfg: &CharlieBotConfig,
  unseen_starts: usize,
) -> StoreResult<Option<DiskShortfall>> {
  let min_free_gib = cfg.server.min_free_disk_gib;
  if min_free_gib <= 0 {
    return Ok(None);
  }
  let mut readings = Vec::new();
  for path in [cfg.charliebot_home.as_path(), Path::new(&cfg.paths.worktree_dir)] {
    let free_gib = free_disk_gib(path).map_err(|error| StoreError::new(error.to_string()))?;
    readings.push((path, free_gib));
  }
  Ok(headroom_shortfall(&readings, min_free_gib, unseen_starts))
}

/// The headroom verdict over each path's free GiB: the first path whose free space, less one measured reserve for each
/// earlier start and this candidate, is below the floor. `None` when every path keeps its headroom.
pub(super) fn headroom_shortfall(
  readings: &[(&Path, f64)],
  min_free_gib: i64,
  unseen_starts: usize,
) -> Option<DiskShortfall> {
  let floor = min_free_gib as f64;
  let reserved = (unseen_starts + 1) as f64 * WORKER_RUN_START_RESERVE_GIB;
  readings
    .iter()
    .find(|(_, free_gib)| free_gib - reserved < floor)
    .map(|(_, free_gib)| DiskShortfall { free_gib: *free_gib, needed_gib: floor + reserved })
}

pub(super) fn nearest_existing_ancestor(path: &Path) -> anyhow::Result<&Path> {
  let mut probe = path;
  while !probe.exists() {
    let parent = probe.parent().ok_or_else(|| anyhow!("no existing ancestor to probe for {}", path.display()))?;
    if parent == probe {
      anyhow::bail!("no existing ancestor to probe for {}", path.display());
    }
    probe = parent;
  }
  Ok(probe)
}

pub(super) fn free_disk_gib_from_statvfs(available_blocks: libc::fsblkcnt_t, fragment_size: libc::c_ulong) -> f64 {
  (available_blocks as f64 * fragment_size as f64) / (1024.0_f64.powi(3))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn headroom_shortfall_is_none_when_every_path_keeps_the_floor() {
    let readings = [(Path::new("/data"), 10.5), (Path::new("/worktrees"), 12.5)];
    assert_eq!(headroom_shortfall(&readings, 10, 0), None);
  }

  #[test]
  fn headroom_shortfall_takes_the_first_path_below_the_floor_and_the_space_one_start_needs() {
    let readings = [(Path::new("/data"), 9.5), (Path::new("/worktrees"), 3.0)];
    let shortfall = headroom_shortfall(&readings, 10, 0).expect("the data path is below the floor");
    assert_eq!(shortfall, DiskShortfall { free_gib: 9.5, needed_gib: 10.5 });
  }

  #[test]
  fn sixteen_gib_starts_many_runs_above_a_ten_gib_floor() {
    let readings = [(Path::new("/data"), 16.0)];
    for earlier_starts in 0..12 {
      assert_eq!(
        headroom_shortfall(&readings, 10, earlier_starts),
        None,
        "start {} keeps the floor",
        earlier_starts + 1
      );
    }
  }

  #[test]
  fn each_candidate_and_earlier_start_keeps_its_reserve_above_the_floor() {
    let readings = [(Path::new("/data"), 16.0)];
    assert_eq!(headroom_shortfall(&readings, 10, 11), None, "12 starts reserve exactly 6 GiB");
    let shortfall = headroom_shortfall(&readings, 10, 12).expect("13 starts reserve more than the 6 GiB headroom");
    assert_eq!(shortfall, DiskShortfall { free_gib: 16.0, needed_gib: 16.5 });
  }
}
