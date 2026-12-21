//! The free-space check that `generate` runs before its first write. A home of `sessions` sessions of a shape needs
//! its estimated allocated size on the disk that holds the output path, plus a reserve beside it: the smaller of the
//! estimate and `RESERVE_CAP_BYTES`. The estimate is the allocated bytes of the home (`st_blocks`, directories
//! included), which is what the free space of the file system drops by. Its constants are measured per shape
//! (`shape_bytes`).

use std::path::Path;

use anyhow::{Result, bail};
use charliebot_disk_sweep::standing::records::free_bytes;

use crate::Shape;

const GIB: u64 = 1 << 30;

/// The largest reserve that a run keeps free beside its home.
const RESERVE_CAP_BYTES: u64 = 10 * GIB;

/// The allocated bytes that a home of a shape holds per session, and the allocated bytes it holds besides its sessions.
struct ShapeBytes {
  per_session: u64,
  fixed: u64,
}

/// The allocated bytes of each shape (`ShapeBytes`). They were measured on an ext4 file system at data version 17, for
/// 3 to 14,451 sessions, while the plan template labelled its intended-work sentences as inferences; the settled
/// `data-nolabel` blocks only shrink the generated pages, so the figures stay upper bounds. Each per-session figure
/// is the steepest slope between consecutive measured session counts, rounded up to a whole byte. Each fixed term is
/// the largest intercept over the measured homes, rounded up to a whole MiB, so every measured home sits at or below
/// its estimate.
const fn shape_bytes(shape: Shape) -> ShapeBytes {
  match shape {
    Shape::Default => ShapeBytes { per_session: 924_093, fixed: 143_654_912 },
    Shape::View => ShapeBytes { per_session: 922_278, fixed: 143_654_912 },
    Shape::Search => ShapeBytes { per_session: 922_479, fixed: 150_994_944 },
    Shape::TaskTree => ShapeBytes { per_session: 947_182, fixed: 136_314_880 },
    Shape::ServeTaskTree => ShapeBytes { per_session: 952_565, fixed: 110_100_480 },
  }
}

/// The estimated allocated bytes of a home of `sessions` sessions of `shape`.
pub(crate) fn estimated_bytes(shape: Shape, sessions: usize) -> Result<u64> {
  let bytes = shape_bytes(shape);
  let per_session = (sessions as u64).checked_mul(bytes.per_session);
  let Some(total) = per_session.and_then(|total| total.checked_add(bytes.fixed)) else {
    bail!("the estimated size of {sessions} sessions overflows");
  };
  Ok(total)
}

/// Refuses a home of `estimate` bytes for `output` when the disk that holds it has less than the estimate and its
/// reserve free. `free` is the free space of that disk, in bytes.
pub(crate) fn decide(output: &Path, estimate: u64, free: u64) -> Result<()> {
  let reserve = estimate.min(RESERVE_CAP_BYTES);
  // A sum past u64::MAX exceeds every free space, so the saturated value still refuses the run.
  let needed = estimate.saturating_add(reserve);
  if free >= needed {
    return Ok(());
  }
  bail!(
    "cannot generate {}: the home needs an estimated {} and a reserve of {} beside it, {} in all, but the disk that \
     holds it has {} free. Use a host with more room, or a smaller --sessions value.",
    output.display(),
    gib(estimate),
    gib(reserve),
    gib(needed),
    gib(free)
  )
}

/// Refuses `generate` for `output` before its first write, when the disk that holds it lacks room for the home and its
/// reserve.
pub(crate) fn check(output: &Path, shape: Shape, sessions: usize) -> Result<()> {
  let estimate = estimated_bytes(shape, sessions)?;
  let free = free_bytes(nearest_existing(output))?;
  decide(output, estimate, free)
}

/// The nearest directory at or above `output` that exists: the file system that the home would be written to. A
/// relative path with no existing ancestor lies under the working directory, which `.` names.
fn nearest_existing(output: &Path) -> &Path {
  output.ancestors().find(|path| path.exists()).unwrap_or(Path::new("."))
}

/// A byte count in GiB, to two decimals.
fn gib(bytes: u64) -> String {
  format!("{:.2} GiB", bytes as f64 / GIB as f64)
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::os::unix::fs::MetadataExt;

  use walkdir::WalkDir;

  use crate::generate::generate;
  use crate::{DATA_VERSION, DEFAULT_SEED, Language};

  use super::*;

  /// The allocated bytes of every file and directory under `home`, the measure the estimate states.
  fn allocated_bytes(home: &Path) -> u64 {
    WalkDir::new(home)
      .into_iter()
      .map(|entry| {
        let entry = entry.expect("a walk of the home");
        entry.metadata().expect("the metadata of a home entry").blocks() * 512
      })
      .sum()
  }

  #[test]
  fn a_home_that_leaves_no_reserve_is_refused_and_its_error_holds_both_sizes() {
    let output = Path::new("/mock-home/out");
    let error = decide(output, 13 * GIB, 14 * GIB).expect_err("14 GiB free is short of 23 GiB");
    let message = format!("{error:#}");
    assert!(message.contains("/mock-home/out"), "the error names the output: {message}");
    assert!(message.contains(&gib(13 * GIB)), "the error names the estimate: {message}");
    assert!(message.contains(&gib(10 * GIB)), "the error names the reserve: {message}");
    assert!(message.contains(&gib(23 * GIB)), "the error names the space needed: {message}");
    assert!(message.contains(&gib(14 * GIB)), "the error names the free space: {message}");
  }

  #[test]
  fn a_home_with_its_reserve_free_starts() {
    let output = Path::new("/mock-home/out");
    decide(output, 13 * GIB, 24 * GIB).expect("24 GiB free covers 23 GiB");
    decide(output, 13 * GIB, 23 * GIB).expect("exactly 23 GiB free covers 23 GiB");
    decide(output, 13 * GIB, 23 * GIB - 1).expect_err("one byte short of 23 GiB is refused");
  }

  #[test]
  fn a_home_of_three_sessions_starts_with_one_gib_free() {
    let estimate = estimated_bytes(Shape::Default, 3).expect("the estimate of three sessions");
    decide(Path::new("/mock-home/out"), estimate, GIB).expect("1 GiB covers a three-session home");
  }

  #[test]
  fn a_run_without_room_creates_nothing_at_or_beside_its_output() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let output = dir.path().join("missing").join("home");
    let free = free_bytes(dir.path()).expect("the free space of the temporary directory");
    // 100 million sessions need about 90 TiB, more than any disk of this host holds.
    let error =
      generate(&output, 100_000_000, DEFAULT_SEED, Shape::Default, Language::Mixed, DATA_VERSION)
        .expect_err("the home does not fit");
    let message = format!("{error:#}");
    assert!(message.contains(&gib(free)), "the error names the free space: {message}");
    assert!(!dir.path().join("missing").exists(), "no directory beside the output");
    assert_eq!(fs::read_dir(dir.path()).expect("the directory").count(), 0);
  }

  /// Each shape's small home is at or below its estimate. The homes write up to about 144 MB each, so the test is an
  /// integration test.
  #[test]
  #[ignore = "integration"]
  fn a_small_home_of_each_shape_is_at_or_below_its_estimate() {
    for (shape, sessions) in [
      (Shape::Default, 3),
      (Shape::View, 3),
      (Shape::Search, 3),
      (Shape::TaskTree, 12),
      (Shape::ServeTaskTree, 240),
    ] {
      let dir = tempfile::tempdir().expect("a temporary directory");
      let home = dir.path().join("home");
      generate(&home, sessions, DEFAULT_SEED, shape, Language::Mixed, DATA_VERSION)
        .expect("the small home");
      let measured = allocated_bytes(&home);
      let estimate = estimated_bytes(shape, sessions).expect("the estimate");
      assert!(measured <= estimate, "{shape:?} with {sessions} sessions: {measured} > {estimate}");
    }
  }
}
