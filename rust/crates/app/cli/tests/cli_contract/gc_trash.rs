//! `charliebot gc-trash` without `--yes`: the trash entries are listed and none is deleted.

use super::support::{Sandbox, run};

#[test]
#[ignore = "integration"]
fn test_gc_trash_dry_run_lists_but_deletes_nothing() {
  let sandbox = Sandbox::new();
  sandbox.write(
    "home/config.yaml",
    &format!("paths:\n  worktree_dir: {}\n", sandbox.root().join("wt").display()),
  );
  sandbox.write("wt/.trash/charliebot-task-a/diff.txt", "content");
  sandbox.write("wt/.trash/charliebot-task-b/diff.txt", "content");

  let finished = run(&mut sandbox.charliebot(&["gc-trash"]));

  assert_eq!(finished.code, 0, "{}", finished.stderr);
  assert!(finished.stdout.contains("charliebot-task-a"), "{}", finished.stdout);
  assert!(finished.stdout.contains("charliebot-task-b"), "{}", finished.stdout);
  assert!(sandbox.root().join("wt/.trash/charliebot-task-a/diff.txt").is_file());
  assert!(sandbox.root().join("wt/.trash/charliebot-task-b/diff.txt").is_file());
}
