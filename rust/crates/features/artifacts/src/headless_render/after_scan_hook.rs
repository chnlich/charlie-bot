//! The hook a close test runs between the scan of a profile's renderer processes and the kill of their matches. A
//! leaf module, so `headless_render` and its test modules reach it without a cycle.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// What a test runs between the scan of a profile's renderer processes and the kill of their matches. It takes the pids
/// that the scan matched.
type AfterScanAction = Box<dyn FnOnce(Vec<u32>) + Send>;

/// The action that runs once, on the first scan of the profile it names, so a test can change a matched process's argv
/// in that window.
static TEST_AFTER_SCAN: Mutex<Option<(PathBuf, AfterScanAction)>> = Mutex::new(None);

/// Sets the action that runs after the next scan of `profile`'s renderer processes.
pub(super) fn set_test_after_scan(profile: &Path, action: impl FnOnce(Vec<u32>) + Send + 'static) {
  let action: AfterScanAction = Box::new(action);
  *TEST_AFTER_SCAN.lock().expect("the test scan hook is not poisoned") =
    Some((profile.to_path_buf(), action));
}

/// Runs the action a test set for `profile`, once, right after `end_renderer_processes` scans it and matches
/// `matched_pids`.
pub(super) fn run_test_after_scan(profile: &Path, matched_pids: Vec<u32>) {
  let action = TEST_AFTER_SCAN
    .lock()
    .expect("the test scan hook is not poisoned")
    .take_if(|(path, _)| path.as_path() == profile)
    .map(|(_, action)| action);
  if let Some(action) = action {
    action(matched_pids);
  }
}
