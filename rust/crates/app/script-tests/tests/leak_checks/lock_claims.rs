//! The claim check on a generated lock file: `rust/Cargo.lock` takes the same three-way merge test as any other claimed
//! path. A claim refuses only where the round's merge conflicts with the claimant's lock entries, names the lock file
//! and the claimant, and an unknown merge refuses.

use std::path::{Path, PathBuf};

use charliebot_shell_harness::{Env, Sandbox};

use super::*;

const LOCK: &str = "rust/Cargo.lock";
const UNPUSHED: &str = "charliebot/task-not-pushed";

/// One `[[package]]` block of a lock: its name, its version and the dependencies it lists.
type Package = (&'static str, &'static str, Vec<&'static str>);

/// The lock of five packages in the alphabetical order cargo writes them: `alpha` depends on `bravo`, `delta` on
/// `charlie` and `echo` on `delta`; `bravo` and `charlie` depend on nothing.
fn base_packages() -> Vec<Package> {
  vec![
    ("alpha", "1.0.0", vec!["bravo"]),
    ("bravo", "1.0.0", vec![]),
    ("charlie", "1.0.0", vec![]),
    ("delta", "1.0.0", vec!["charlie"]),
    ("echo", "1.0.0", vec!["delta"]),
  ]
}

/// The text of a lock file that holds `packages`, laid out as cargo writes it: a `version` line, then one
/// `[[package]]` block per package with its `dependencies` list.
fn lock_text(packages: &[Package]) -> String {
  let mut text = String::from("version = 4\n");
  for (name, version, dependencies) in packages {
    text.push_str(&format!("\n[[package]]\nname = \"{name}\"\nversion = \"{version}\"\n"));
    if !dependencies.is_empty() {
      text.push_str("dependencies = [\n");
      for dependency in dependencies {
        text.push_str(&format!(" \"{dependency}\",\n"));
      }
      text.push_str("]\n");
    }
  }
  text
}

/// Writes `text` as the lock file of `clone`.
fn write_lock(clone: &Path, text: &str) {
  std::fs::create_dir_all(clone.join("rust")).unwrap();
  std::fs::write(clone.join(LOCK), text).unwrap();
}

/// A work clone whose origin/main holds the lock `main`. The claimant branch on origin commits the lock `claimant`, and
/// the topic branch, HEAD_BRANCH, commits the lock `topic`: each branch is one commit ahead of main.
fn lock_repo(sandbox: &Sandbox, env: &Env, main: &str, claimant: &str, topic: &str) -> PathBuf {
  let origin = sandbox.dir("origin.git");
  let clone = sandbox.dir("clone");
  git(env, sandbox.root(), &["init", "--bare", "-q", origin.to_str().unwrap()]);
  git(env, sandbox.root(), &["init", "-q", "-b", "main", clone.to_str().unwrap()]);
  git(env, &clone, &["remote", "add", "origin", origin.to_str().unwrap()]);
  write_lock(&clone, main);
  git(env, &clone, &["add", LOCK]);
  git(env, &clone, &["commit", "-q", "-m", "lock"]);
  git(env, &clone, &["push", "-q", "origin", "main"]);
  git(env, &clone, &["switch", "-q", "-c", OTHER_CLAIMANT]);
  write_lock(&clone, claimant);
  git(env, &clone, &["commit", "-q", "-am", "claimant lock"]);
  git(env, &clone, &["push", "-q", "origin", OTHER_CLAIMANT]);
  git(env, &clone, &["switch", "-q", "main"]);
  git(env, &clone, &["switch", "-q", "-c", HEAD_BRANCH]);
  write_lock(&clone, topic);
  git(env, &clone, &["commit", "-q", "-am", "topic lock"]);
  clone
}

#[test]
#[ignore = "integration"]
fn a_pr_create_passes_a_lock_claim_whose_lock_change_touches_other_packages_and_names_it() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  // The claimant adds charlie to alpha's dependencies; the round drops echo's dependency on delta. Neither edit
  // touches the other's block, so the merge keeps both.
  let mut claimant = base_packages();
  claimant[0].2.push("charlie");
  let mut topic = base_packages();
  topic[4].2.clear();
  let clone = lock_repo(
    &sandbox,
    &env,
    &lock_text(&base_packages()),
    &lock_text(&claimant),
    &lock_text(&topic),
  );
  let body = body_file(&sandbox, "body.md", CLEAN_BODY);
  write_inflight_list(&env, &[(LOCK, OTHER_CLAIMANT)]);

  let run = pr_create(&env, &clone, &body);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    run.stderr.lines().any(|line| line.contains("claim passed")
      && line.contains(LOCK)
      && line.contains(OTHER_CLAIMANT)),
    "the passed claim names the lock file and its claimant: {}",
    run.stderr
  );
  assert!(gh_log_lines(&gh_log)[0].contains("pr create"), "{}", gh_log_lines(&gh_log)[0]);
}

#[test]
#[ignore = "integration"]
fn a_pr_create_refuses_a_lock_claim_that_bumps_the_same_package_as_the_round_and_names_it() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  // Both sides bump bravo to different versions, so the one version line conflicts.
  let mut claimant = base_packages();
  claimant[1].1 = "1.1.0";
  let mut topic = base_packages();
  topic[1].1 = "1.2.0";
  let clone = lock_repo(
    &sandbox,
    &env,
    &lock_text(&base_packages()),
    &lock_text(&claimant),
    &lock_text(&topic),
  );
  let body = body_file(&sandbox, "body.md", CLEAN_BODY);
  write_inflight_list(&env, &[(LOCK, OTHER_CLAIMANT)]);

  let run = pr_create(&env, &clone, &body);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run.stderr.lines().any(|line| line.contains(LOCK)
      && line.contains(OTHER_CLAIMANT)
      && line.contains("conflicts")),
    "the refusal names the lock file, the claimant and the conflict: {}",
    run.stderr
  );
  assert!(gh_log_lines(&gh_log).is_empty(), "no pull request was created");
}

#[test]
#[ignore = "integration"]
fn a_pr_create_refuses_a_lock_claim_that_removes_a_package_the_round_bumps_and_names_it() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  // The claimant removes echo's block, and the round bumps echo: both edits meet in the same block.
  let mut claimant = base_packages();
  claimant.retain(|package| package.0 != "echo");
  let mut topic = base_packages();
  topic[4].1 = "1.1.0";
  let clone = lock_repo(
    &sandbox,
    &env,
    &lock_text(&base_packages()),
    &lock_text(&claimant),
    &lock_text(&topic),
  );
  let body = body_file(&sandbox, "body.md", CLEAN_BODY);
  write_inflight_list(&env, &[(LOCK, OTHER_CLAIMANT)]);

  let run = pr_create(&env, &clone, &body);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run.stderr.lines().any(|line| line.contains(LOCK)
      && line.contains(OTHER_CLAIMANT)
      && line.contains("conflicts")),
    "the refusal names the lock file, the claimant and the conflict: {}",
    run.stderr
  );
  assert!(gh_log_lines(&gh_log).is_empty(), "no pull request was created");
}

#[test]
#[ignore = "integration"]
fn a_pr_create_refuses_a_lock_claim_whose_claimant_branch_origin_lacks_and_names_the_cause() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  // The claimant branch on origin differs from main, but the list names UNPUSHED, which origin lacks.
  let mut claimant = base_packages();
  claimant[0].2.push("charlie");
  let mut topic = base_packages();
  topic[1].1 = "1.2.0";
  let clone = lock_repo(
    &sandbox,
    &env,
    &lock_text(&base_packages()),
    &lock_text(&claimant),
    &lock_text(&topic),
  );
  let body = body_file(&sandbox, "body.md", CLEAN_BODY);
  write_inflight_list(&env, &[(LOCK, UNPUSHED)]);

  let run = pr_create(&env, &clone, &body);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run.stderr.lines().any(|line| {
      line.contains(LOCK)
        && line.contains(UNPUSHED)
        && line.contains("cannot read the claimant ref")
    }),
    "the refusal names the lock file, the claimant and the cause: {}",
    run.stderr
  );
  assert!(gh_log_lines(&gh_log).is_empty(), "no pull request was created");
}
