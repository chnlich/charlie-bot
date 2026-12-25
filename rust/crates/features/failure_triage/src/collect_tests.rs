use std::fs;

use crate::{ScanOptions, collect};

/// Git prints its `fatal:` line after the preamble, past the example's cut: the example keeps it, and the signature,
/// which LESSONS.md quotes as a key, stays as it was.
#[test]
fn a_log_example_keeps_the_fatal_line_that_lies_past_the_cut() {
  let root = tempfile::tempdir().unwrap();
  let log_dir = root.path().join("logs");
  fs::create_dir_all(&log_dir).unwrap();
  fs::write(
    log_dir.join("server_20261025_120000.log"),
    concat!(
      "2026-10-25 19:00:00.000Z [error    ] git/worktree_add.rs:119      worktree_create_failed         ",
      "repo=/srv/synthetic/workspace/sample-repo branch=user/sample-feature-step-time-r5 ",
      "worktree=/srv/synthetic/worktrees/sample-repo-user-sample-feature-step-time-r5 base_branch=main ",
      "start_point=origin/main stdout='' stderr=\"Preparing worktree (new branch ",
      "'user/sample-feature-step-time-r5')\\nfatal: a branch named 'user/sample-feature-step-time-r5' ",
      "already exists\"\n",
    ),
  )
  .unwrap();
  let options = ScanOptions::new(
    root.path().join("home"),
    log_dir,
    Some("2026-10-18T00:00:00-07:00"),
    Some("2026-11-02T00:00:00-08:00"),
  )
  .expect("the test window is valid");
  let collected = collect(&options).unwrap().signatures;
  let example = &collected[0].example_error;
  assert!(example.starts_with("repo="), "{example}");
  assert!(example.contains("\nfatal: a branch named"), "{example}");
  assert!(example.chars().count() <= 200, "{example}");
  assert_eq!(
    collected[0].signature,
    "log:worktree_create_failed:repo=/srv/synthetic/workspace/sample-repo branch=user/sample-feature-step-time-r5 \
     worktree=/srv/synthetic/worktrees/sample-repo-user-sample-feature-step-time-r5 base_branch=main \
     start_point=origin/main stdout= stderr=Preparing worktree (new"
  );
}
