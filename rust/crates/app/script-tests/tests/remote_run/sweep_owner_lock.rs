//! The hourly sweep's waits on the tree owner lock. A lock that another process holds ends the sweep
//! inside its budget, with the lock named on stderr and in the result line. With the lock free, the
//! same sweep removes the same tree.

use super::*;

/// Holds `tree-owners.lock` in `base` from this process until the returned file is dropped.
fn hold_tree_owners_lock(base: &Path) -> fs::File {
  let lock = fs::OpenOptions::new()
    .read(true)
    .write(true)
    .create(true)
    .truncate(false)
    .open(base.join("tree-owners.lock"))
    .expect("open the tree owner lock");
  // SAFETY: `lock` is open in this function, so its descriptor is valid; `flock` reads no memory.
  assert_eq!(
    unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
    0,
    "lock the tree owners"
  );
  lock
}

/// A tree of a gone local root, with a Git repository and its owner record. The sweep removes such
/// a tree at once when the lock is free.
fn install_gone_tree(sandbox: &Sandbox, base: &Path, name: &str) -> PathBuf {
  let tree = base.join("trees").join(name);
  fs::create_dir_all(&tree).expect("the gone tree");
  fs::write(tree.join("leftover.txt"), "stale\n").expect("the gone tree file");
  make_git_repo(&tree);
  let gone_owner = sandbox.root().join(format!("gone-owner-{name}"));
  fs::write(base.join("tree-owners").join(name), owner_record("host-a", &gone_owner))
    .expect("the gone owner record");
  tree
}

/// The sweep's environment against the stand-in build home, with its budget set to `seconds`.
fn budgeted_env(sandbox: &Sandbox, seconds: u64) -> Env {
  let mut env = fake_build_home_env(sandbox);
  env.insert("REMOTE_RUN_SWEEP_BUDGET_SECS".to_string(), seconds.to_string());
  env
}

/// With `tree-owners.lock` held by another process, the sweep ends inside its budget. It removes
/// nothing, names the lock on stderr, and its result line says the lock stayed held.
#[test]
#[ignore = "integration"]
fn a_sweep_whose_tree_owner_lock_stays_held_stops_within_its_budget() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let base = install_fake_build_home(&sandbox);
  let tree = install_gone_tree(&sandbox, &base, "held-tree");
  let _held = hold_tree_owners_lock(&base);
  let env = budgeted_env(&sandbox, 3);

  let started = Instant::now();
  let run = run_runner(&env, &project, &["--sweep"]);
  let elapsed = started.elapsed();

  let output = format!("{}{}", run.stdout, run.stderr);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(elapsed < Duration::from_secs(3 + 15), "the sweep waited past its budget: {elapsed:?}");
  assert!(output.contains("cut short: yes"), "{}", run.describe());
  assert!(output.contains("the tree owner lock stayed held on "), "{}", run.describe());
  assert!(
    run.stderr.contains("the tree owner lock stayed held past the sweep budget"),
    "{}",
    run.describe()
  );
  assert!(tree.exists(), "the sweep removed a tree under the held lock: {}", run.describe());
}

/// With the lock free, the same sweep removes the tree it removed before, and its result line has
/// no lock clause.
#[test]
#[ignore = "integration"]
fn a_sweep_with_the_tree_owner_lock_free_removes_the_same_tree() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let base = install_fake_build_home(&sandbox);
  let tree = install_gone_tree(&sandbox, &base, "free-tree");
  let env = budgeted_env(&sandbox, 3);

  let run = run_runner(&env, &project, &["--sweep"]);

  let output = format!("{}{}", run.stdout, run.stderr);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    output.contains("sweep: removed 1 trees, kept 0 trees, not reached 0 trees, room: "),
    "{}",
    run.describe()
  );
  assert!(output.contains("cut short: no"), "{}", run.describe());
  assert!(!output.contains("tree owner lock stayed held"), "{}", run.describe());
  assert!(!tree.exists(), "the sweep kept the tree: {}", run.describe());
}
