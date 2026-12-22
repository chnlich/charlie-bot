//! The cron prompt files a release serves: a load reads each relative `prompt_file`, of a task or of one of its steps,
//! from the served tree of the repo root, so a checkout or a pull in the runtime clone leaves the loaded text as it is.

use std::path::Path;

use crate::loader::{CronSnapshot, load_snapshot_for_paths};
use crate::test_support::checkout_at;

const DIRECTION: &str = "dev/improve/synthetic-direction.md";
const PROMPT: &str = "prompts/cron/synthetic/prompt.md";

fn write_repo_file(root: &Path, repo_path: &str, text: &str) {
  let path = root.join(repo_path);
  std::fs::create_dir_all(path.parent().expect("a repository file has a directory"))
    .expect("the file's directory");
  std::fs::write(path, text).expect("the repository file");
}

/// A cron directory with a task that names the `dev/improve/` file, a task that names the `prompts/` file, and a
/// stepped task that names both.
fn write_cron_tasks(cron: &Path) {
  std::fs::create_dir_all(cron).expect("the cron directory");
  std::fs::write(
    cron.join("direction.yaml"),
    format!("cron: 0 8 * * *\nprompt_file: {DIRECTION}\n"),
  )
  .expect("the direction task");
  std::fs::write(cron.join("prompt.yaml"), format!("cron: 0 9 * * *\nprompt_file: {PROMPT}\n"))
    .expect("the prompt task");
  let stepped = format!(
    "cron: 0 10 * * *\nsteps:\n  - name: first\n    prompt_file: {PROMPT}\n  - name: second\n    \
     prompt_file: {DIRECTION}\n"
  );
  std::fs::write(cron.join("stepped.yaml"), stepped).expect("the stepped task");
}

fn write_both_prompts(root: &Path, direction: &str, prompt: &str) {
  write_repo_file(root, DIRECTION, direction);
  write_repo_file(root, PROMPT, prompt);
}

fn assert_loads_clean(snapshot: &CronSnapshot) {
  assert!(snapshot.errors.is_empty(), "{:?}", snapshot.errors);
  assert_eq!(
    snapshot.tasks.len(),
    3,
    "{:?}",
    snapshot.tasks.iter().map(|task| &task.name).collect::<Vec<_>>()
  );
}

/// The loaded prompt text of the task `name`, and of each of its steps in order.
fn prompts_of(snapshot: &CronSnapshot, name: &str) -> Vec<String> {
  let task = snapshot.tasks.iter().find(|task| task.name == name).expect("the loaded task");
  let steps = task.steps.iter().flatten().map(|step| step.prompt.clone().expect("the step's text"));
  task.prompt.iter().cloned().chain(steps).collect()
}

#[test]
fn a_release_serves_the_prompt_files_under_prompts_and_dev_improve_that_the_checkout_lacks() {
  let release = tempfile::tempdir().expect("a release");
  write_both_prompts(release.path(), "release direction\n", "release prompt\n");
  let checkout = tempfile::tempdir().expect("a checkout without the prompt files");
  let cron = tempfile::tempdir().expect("a cron directory");
  write_cron_tasks(cron.path());
  let repo = checkout_at(checkout.path()).with_release_dir(release.path().to_path_buf());

  let snapshot = load_snapshot_for_paths(cron.path(), &repo, &[]).expect("the snapshot");

  assert_loads_clean(&snapshot);
  assert_eq!(prompts_of(&snapshot, "direction"), ["release direction\n"]);
  assert_eq!(prompts_of(&snapshot, "prompt"), ["release prompt\n"]);
  assert_eq!(prompts_of(&snapshot, "stepped"), ["release prompt\n", "release direction\n"]);
}

#[test]
fn a_checkout_copy_changed_after_the_load_leaves_the_release_text_loaded() {
  let release = tempfile::tempdir().expect("a release");
  write_both_prompts(release.path(), "release direction\n", "release prompt\n");
  let checkout = tempfile::tempdir().expect("a checkout");
  write_both_prompts(checkout.path(), "checkout direction\n", "checkout prompt\n");
  let cron = tempfile::tempdir().expect("a cron directory");
  write_cron_tasks(cron.path());
  let repo = checkout_at(checkout.path()).with_release_dir(release.path().to_path_buf());
  let first = load_snapshot_for_paths(cron.path(), &repo, &[]).expect("the first snapshot");
  assert_eq!(prompts_of(&first, "prompt"), ["release prompt\n"]);

  write_both_prompts(
    checkout.path(),
    "checkout direction, changed\n",
    "checkout prompt, changed\n",
  );
  // A login-host list that differs from the first load's is a cache miss, so this load reads the files again.
  let second = load_snapshot_for_paths(cron.path(), &repo, &["fresh-load-host".to_string()])
    .expect("the second snapshot");

  assert_loads_clean(&second);
  assert_eq!(prompts_of(&second, "direction"), ["release direction\n"]);
  assert_eq!(prompts_of(&second, "prompt"), ["release prompt\n"]);
  assert_eq!(prompts_of(&second, "stepped"), ["release prompt\n", "release direction\n"]);
}

#[test]
fn without_a_release_the_checkout_serves_the_prompt_files() {
  let release = tempfile::tempdir().expect("a directory that is no release");
  let checkout = tempfile::tempdir().expect("a checkout");
  write_both_prompts(checkout.path(), "checkout direction\n", "checkout prompt\n");
  let cron = tempfile::tempdir().expect("a cron directory");
  write_cron_tasks(cron.path());
  let repo = checkout_at(checkout.path()).with_release_dir(release.path().to_path_buf());

  let snapshot = load_snapshot_for_paths(cron.path(), &repo, &[]).expect("the snapshot");

  assert_loads_clean(&snapshot);
  assert_eq!(prompts_of(&snapshot, "direction"), ["checkout direction\n"]);
  assert_eq!(prompts_of(&snapshot, "stepped"), ["checkout prompt\n", "checkout direction\n"]);
}

#[test]
fn a_release_without_dev_improve_reads_the_dev_improve_files_from_the_checkout() {
  let release = tempfile::tempdir().expect("a release that holds prompts and no dev/improve");
  write_repo_file(release.path(), PROMPT, "release prompt\n");
  let checkout = tempfile::tempdir().expect("a checkout");
  write_repo_file(checkout.path(), DIRECTION, "checkout direction\n");
  let cron = tempfile::tempdir().expect("a cron directory");
  write_cron_tasks(cron.path());
  let repo = checkout_at(checkout.path()).with_release_dir(release.path().to_path_buf());

  let snapshot = load_snapshot_for_paths(cron.path(), &repo, &[]).expect("the snapshot");

  assert_loads_clean(&snapshot);
  assert_eq!(prompts_of(&snapshot, "direction"), ["checkout direction\n"]);
  assert_eq!(prompts_of(&snapshot, "prompt"), ["release prompt\n"]);
}

#[test]
fn a_prompt_file_that_the_served_root_lacks_fails_naming_the_release_path_it_read() {
  let release = tempfile::tempdir().expect("a release with an empty prompts directory");
  std::fs::create_dir_all(release.path().join("prompts")).expect("the prompts directory");
  let checkout = tempfile::tempdir().expect("a checkout that holds the file");
  write_both_prompts(checkout.path(), "checkout direction\n", "checkout prompt\n");
  let cron = tempfile::tempdir().expect("a cron directory");
  write_cron_tasks(cron.path());
  let repo = checkout_at(checkout.path()).with_release_dir(release.path().to_path_buf());

  let snapshot = load_snapshot_for_paths(cron.path(), &repo, &[]).expect("the snapshot");

  let error =
    snapshot.errors.iter().find(|error| error.name == "prompt").expect("the prompt task's error");
  assert!(error.error.contains("prompt_file unreadable"), "{}", error.error);
  assert!(
    error.error.contains(&release.path().join(PROMPT).display().to_string()),
    "{}",
    error.error
  );
  // The stepped task's first step names the same missing file under `prompts/`.
  assert!(snapshot.errors.iter().any(|error| error.name == "stepped"), "{:?}", snapshot.errors);
  let loaded: Vec<&str> = snapshot.tasks.iter().map(|task| task.name.as_str()).collect();
  assert_eq!(loaded, ["direction"], "the task that names only the checkout's file still loads");
}

#[test]
fn a_release_serves_a_development_cron_prompt_under_dev_cron() {
  const DEV_PROMPT: &str = "dev/cron/tenx_project/prompt.md";
  let release = tempfile::tempdir().expect("a release");
  write_repo_file(release.path(), DEV_PROMPT, "release prompt\n");
  let checkout = tempfile::tempdir().expect("a checkout");
  write_repo_file(checkout.path(), DEV_PROMPT, "checkout prompt\n");
  let cron = tempfile::tempdir().expect("a cron directory");
  std::fs::write(
    cron.path().join("tenx-project.yaml"),
    format!("cron: 0 9 * * *\nprompt_file: {DEV_PROMPT}\n"),
  )
  .expect("the task file");
  let repo = checkout_at(checkout.path()).with_release_dir(release.path().to_path_buf());

  let snapshot = load_snapshot_for_paths(cron.path(), &repo, &[]).expect("the snapshot");

  assert!(snapshot.errors.is_empty(), "{:?}", snapshot.errors);
  assert_eq!(prompts_of(&snapshot, "tenx-project"), ["release prompt\n"]);
}
