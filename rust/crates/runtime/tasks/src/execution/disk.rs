//! Disk headroom for a launch: the free space of a path, and whether an error is an out-of-space failure.

use anyhow::{Context, anyhow};
use charliebot_core::config::CharlieBotConfig;
use charliebot_store::{StoreError, StoreResult};
use std::collections::HashSet;
use std::error::Error;
use std::path::Path;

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

/// The worker launch's free-space check for the data and worktree filesystems (`_disk_headroom_withhold_reason`).
/// `unseen_starts` counts the runs that the current pass started whose disk use is not visible yet; each takes one
/// floor of space from the check, so one pass does not fill the disk.
pub(super) fn disk_headroom_withhold_reason(
  cfg: &CharlieBotConfig,
  unseen_starts: usize,
) -> StoreResult<Option<String>> {
  let min_free_gib = cfg.server.min_free_disk_gib;
  if min_free_gib <= 0 {
    return Ok(None);
  }
  let mut readings = Vec::new();
  for path in [cfg.charliebot_home.as_path(), Path::new(&cfg.paths.worktree_dir)] {
    let free_gib = free_disk_gib(path).map_err(|error| StoreError::new(error.to_string()))?;
    readings.push((path, free_gib));
  }
  Ok(headroom_reason(&readings, min_free_gib, unseen_starts))
}

/// The headroom verdict over each path's free GiB: the first path whose free space, less one floor for each unseen
/// start, is below the floor. `None` when every path keeps its headroom.
pub(super) fn headroom_reason(readings: &[(&Path, f64)], min_free_gib: i64, unseen_starts: usize) -> Option<String> {
  let floor = min_free_gib as f64;
  let reserved = unseen_starts as f64 * floor;
  readings.iter().find(|(_, free_gib)| free_gib - reserved < floor).map(|(path, free_gib)| {
    let reserve = if unseen_starts == 0 {
      String::new()
    } else {
      format!(", {reserved:.1} GiB reserved for {unseen_starts} run(s) started this pass")
    };
    format!("disk free {free_gib:.1} GiB{reserve}, below {min_free_gib} GiB ({})", path.display())
  })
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
  fn headroom_reason_passes_when_every_path_keeps_the_floor() {
    let readings = [(Path::new("/data"), 10.0), (Path::new("/worktrees"), 12.5)];
    assert_eq!(headroom_reason(&readings, 10, 0), None);
  }

  #[test]
  fn headroom_reason_names_the_first_path_below_the_floor() {
    let readings = [(Path::new("/data"), 9.5), (Path::new("/worktrees"), 3.0)];
    let reason = headroom_reason(&readings, 10, 0).expect("the data path is below the floor");
    assert!(reason.contains("disk free 9.5 GiB") && reason.contains("below 10 GiB"), "{reason}");
    assert!(reason.contains("/data") && !reason.contains("/worktrees"), "{reason}");
  }

  #[test]
  fn each_unseen_start_takes_one_floor_from_the_check() {
    let readings = [(Path::new("/data"), 25.0)];
    assert_eq!(headroom_reason(&readings, 10, 1), None, "25 - 10 keeps the floor");
    let reason = headroom_reason(&readings, 10, 2).expect("25 - 20 is below the floor");
    assert!(reason.contains("reserved for 2 run(s)"), "{reason}");
  }
}
