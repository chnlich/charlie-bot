//! Test stacks whose disk-headroom threshold the test sets: a first boot's stack, and the next boot's stack on an earlier
//! home. The launch decision reads the threshold, so a test that holds a run for disk names it through these.

use std::sync::Arc;

use tempfile::TempDir;

use super::{BackendOption, PackageRegistration, Stack, config, registry};

impl Stack {
  /// A stack with scripted backend options, one additional package registration and the disk-headroom threshold
  /// `min_free_disk_gib`.
  pub async fn start_with_package_min_free_disk_gib(
    options: Vec<BackendOption>,
    pool: Vec<String>,
    min_free_disk_gib: i64,
    extra: PackageRegistration,
  ) -> anyhow::Result<Stack> {
    let home = tempfile::tempdir()?;
    let cfg = config(home.path(), options, pool, min_free_disk_gib);
    Stack::assemble(Arc::new(home), cfg, registry(Some(extra))?).await
  }

  /// The stack of the next boot on an earlier home, with one additional package registration and the disk-headroom
  /// threshold `min_free_disk_gib`.
  pub async fn start_on_home_with_package(
    home: Arc<TempDir>,
    options: Vec<BackendOption>,
    pool: Vec<String>,
    min_free_disk_gib: i64,
    extra: PackageRegistration,
  ) -> anyhow::Result<Stack> {
    let cfg = config(home.path(), options, pool, min_free_disk_gib);
    Stack::assemble(home, cfg, registry(Some(extra))?).await
  }
}
