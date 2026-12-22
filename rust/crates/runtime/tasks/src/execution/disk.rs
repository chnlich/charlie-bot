//! Disk headroom for a launch: the free space of a path, and whether an error is an out-of-space failure.

use anyhow::{Context, anyhow};
use charliebot_core::config::{CharlieBotConfig, REPO_LESS_SCRIPT_RUN_MIN_FREE_GIB};
use charliebot_store::metadata::{SessionMetadata, TaskType};
use charliebot_store::run_records::{RunKind, RunRecord};
use charliebot_store::{StoreError, StoreResult};
use std::collections::HashSet;
use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Each start reserves 0.5 GiB, for every run kind. The live figures behind the size are 0.27 GiB for one `git reset`,
/// 0.23 GiB for a fresh clone and about 0.1 GiB per worktree; the reserve is the larger of these with room to spare.
const WORKER_RUN_START_RESERVE_GIB: f64 = 0.5;

/// Whether an error or one of its sources reports ENOSPC or EDQUOT. The store flattens filesystem errors into its
/// message text (`StoreError::Failure`), so a message that carries the errno's `(os error N)` suffix counts too.
pub fn is_out_of_space_error(error: &(dyn Error + 'static)) -> bool {
  let out_of_space_suffixes =
    [format!("(os error {})", libc::ENOSPC), format!("(os error {})", libc::EDQUOT)];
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

/// What the headroom check refuses: the first path that lacks room, its free GiB, and the free GiB one start
/// needs there.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct DiskShortfall {
  pub(super) path: PathBuf,
  pub(super) free_gib: f64,
  pub(super) needed_gib: f64,
}

/// Whether a worker run is a repository-less script run: a work run of a script-run task that names no repository. The
/// task names its repository, while the run records one only once its worktree exists, so a queued run reads the task.
/// Its launch keeps the floor `floor_gib` gives it, and it takes no place in the queue order of the held runs.
pub(super) fn is_repo_less_script_run(meta: &SessionMetadata, run: &RunRecord) -> bool {
  let task = meta.task.as_ref();
  matches!(run.kind, RunKind::Work)
    && task.and_then(|task| task.task_type) == Some(TaskType::ScriptRun)
    && task.and_then(|task| task.repo_path.as_deref()).is_none_or(str::is_empty)
}

/// The free GiB of the filesystem holding a path, as the headroom check reads it. The production adapter reads the
/// filesystem (`free_disk_gib`); a test stack sets its own reading.
pub type FreeDiskProbe = Arc<dyn Fn(&Path) -> anyhow::Result<f64> + Send + Sync>;

/// The floor a worker launch keeps: the configured floor, or for a repository-less script run the smaller of that floor
/// and `REPO_LESS_SCRIPT_RUN_MIN_FREE_GIB`, so a configured floor below the constant is never made stricter.
pub(super) fn floor_gib(configured_gib: i64, repo_less_script: bool) -> i64 {
  if repo_less_script {
    configured_gib.min(REPO_LESS_SCRIPT_RUN_MIN_FREE_GIB)
  } else {
    configured_gib
  }
}

/// Each headroom path's free GiB, read once through `free_disk`: the data path, then the worktree path. Empty when the
/// check is off, so no disk is read for it.
pub(super) fn headroom_readings<'a>(
  cfg: &'a CharlieBotConfig,
  free_disk: &FreeDiskProbe,
) -> StoreResult<Vec<(&'a Path, f64)>> {
  if cfg.server.min_free_disk_gib <= 0 {
    return Ok(Vec::new());
  }
  let mut readings = Vec::new();
  for path in [cfg.charliebot_home.as_path(), Path::new(&cfg.paths.worktree_dir)] {
    let free_gib = (*free_disk)(path).map_err(|error| StoreError::new(error.to_string()))?;
    readings.push((path, free_gib));
  }
  Ok(readings)
}

/// The worker launch's free-space check for the data and worktree filesystems, which the launch and the held-run pass
/// take. A held run's read takes the same verdict over one reading of each path. `unseen_starts` counts the starts in
/// flight; the candidate start also reserves its measured early use. `repo_less_script` selects the floor `floor_gib`
/// gives such a run.
pub(super) fn disk_headroom_shortfall(
  cfg: &CharlieBotConfig,
  free_disk: &FreeDiskProbe,
  unseen_starts: usize,
  repo_less_script: bool,
) -> StoreResult<Option<DiskShortfall>> {
  let readings = headroom_readings(cfg, free_disk)?;
  Ok(headroom_shortfall(
    &readings,
    floor_gib(cfg.server.min_free_disk_gib, repo_less_script),
    unseen_starts,
  ))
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
  readings.iter().find(|(_, free_gib)| free_gib - reserved < floor).map(|(path, free_gib)| {
    DiskShortfall { path: path.to_path_buf(), free_gib: *free_gib, needed_gib: floor + reserved }
  })
}

pub(super) fn nearest_existing_ancestor(path: &Path) -> anyhow::Result<&Path> {
  let mut probe = path;
  while !probe.exists() {
    let parent = probe
      .parent()
      .ok_or_else(|| anyhow!("no existing ancestor to probe for {}", path.display()))?;
    if parent == probe {
      anyhow::bail!("no existing ancestor to probe for {}", path.display());
    }
    probe = parent;
  }
  Ok(probe)
}

pub(super) fn free_disk_gib_from_statvfs(
  available_blocks: libc::fsblkcnt_t,
  fragment_size: libc::c_ulong,
) -> f64 {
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
    assert_eq!(shortfall, DiskShortfall { path: "/data".into(), free_gib: 9.5, needed_gib: 10.5 });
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
    let shortfall = headroom_shortfall(&readings, 10, 12)
      .expect("13 starts reserve more than the 6 GiB headroom");
    assert_eq!(shortfall, DiskShortfall { path: "/data".into(), free_gib: 16.0, needed_gib: 16.5 });
  }

  #[test]
  fn a_repo_less_script_run_starts_at_two_gib_plus_its_reserve() {
    let floor = REPO_LESS_SCRIPT_RUN_MIN_FREE_GIB;
    assert_eq!(
      headroom_shortfall(&[(Path::new("/data"), 5.0)], floor, 0),
      None,
      "5 GiB holds a 2 GiB floor"
    );
    assert_eq!(
      headroom_shortfall(&[(Path::new("/data"), 2.5)], floor, 0),
      None,
      "2.5 GiB keeps 2 GiB after its reserve"
    );
    assert!(
      headroom_shortfall(&[(Path::new("/data"), 2.4)], floor, 0).is_some(),
      "2.4 GiB leaves less than 2 GiB"
    );
    assert!(headroom_shortfall(&[(Path::new("/data"), 1.0)], floor, 0).is_some(), "1 GiB is held");
  }

  #[test]
  fn a_repo_less_script_run_is_a_work_run_of_a_script_task_that_names_no_repo() {
    use charliebot_store::metadata::{TaskProfile, TaskSpec};
    let task = |repo_path: Option<&str>| {
      let mut meta = SessionMetadata::new("session", "name", TaskProfile::Worker);
      meta.task = Some(TaskSpec {
        task_type: Some(TaskType::ScriptRun),
        repo_path: repo_path.map(str::to_string),
        ..TaskSpec::default()
      });
      meta
    };
    let work = super::super::support::worker_run_record("session", "run", "backend", None);
    assert!(is_repo_less_script_run(&task(None), &work));
    assert!(
      !is_repo_less_script_run(&task(Some("/repo")), &work),
      "a queued run of a script task with a repo keeps the configured floor: its own run names no repo until its worktree exists"
    );
    let review = RunRecord { kind: RunKind::Review, ..work.clone() };
    assert!(!is_repo_less_script_run(&task(None), &review), "only a work run is repo-less");
  }

  #[test]
  fn a_repo_less_script_run_floor_is_the_smaller_of_two_gib_and_the_configured_floor() {
    assert_eq!(
      floor_gib(10, true),
      REPO_LESS_SCRIPT_RUN_MIN_FREE_GIB,
      "the default floor gives the lane its 2 GiB"
    );
    assert_eq!(
      floor_gib(1, true),
      1,
      "a lower configured floor is never made stricter for the lane"
    );
    assert_eq!(floor_gib(10, false), 10, "every other worker run keeps the configured floor");
  }
}
