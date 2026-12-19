use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::Instant;

use charliebot_agents::transport::cgroup::SessionCgroupConfig;
use charliebot_core::github_rest;
use charliebot_core::repo_root::REPO_ROOT_ENV;
use charliebot_shell_harness::write_executable;
use charliebot_store::metadata::UtcDateTime;
use charliebot_store::{layout, run_records};

use crate::land_queue::wake_cgroup::test_config;

use super::ci_gate::{ObservedRun, PagedRead, QUEUE_WAIT, RunsRead, TIMEOUT_SECS, newest_pull_request_runs};
use super::junit::{JobFailures, TestId};
use super::record::{MAX_FIX_ROUNDS, STATE_LANDING_ERROR, read_landing_record};
use super::tests::{ADDED_INTEGRATION, PARENT_INTEGRATION};
use super::watch_clock::RateLimited;

use super::*;

mod completion_judgment;
mod concluded_wait;
mod continuation_repair;
mod job_rerun;
mod newest_main;
mod replaced_runs;
mod unlisted_head;
mod unstarted_jobs;

/// One synthetic repository with a bare `origin.git` beside it, on branch *branch*.
fn synthetic_repo(root: &Path, branch: &str) -> std::path::PathBuf {
  synthetic_repo_inner(root, branch, false)
}

fn synthetic_queue_repo(root: &Path, branch: &str) -> std::path::PathBuf {
  synthetic_repo_inner(root, branch, true)
}

fn synthetic_repo_inner(root: &Path, branch: &str, scan_pushes: bool) -> std::path::PathBuf {
  let repo = root.join("repo");
  fs::create_dir(&repo).expect("repository directory is created");
  assert!(
    Command::new("git").args(["init", "-q", "-b", "main"]).arg(&repo).status().expect("git is installed").success()
  );
  assert!(
    Command::new("git")
      .arg("-C")
      .arg(&repo)
      .args(["config", "user.email", "synthetic@example.test"])
      .status()
      .unwrap()
      .success()
  );
  assert!(
    Command::new("git").arg("-C").arg(&repo).args(["config", "user.name", "Synthetic"]).status().unwrap().success()
  );
  let origin = root.join("origin.git");
  assert!(
    Command::new("git")
      .args(["init", "-q", "--bare", "--initial-branch=main"])
      .arg(&origin)
      .status()
      .unwrap()
      .success()
  );
  if scan_pushes {
    charliebot_shell_harness::install_pre_receive_leak_scan(&origin, root)
      .expect("the origin leak scanner is installed");
  }
  fs::write(repo.join("tracked.txt"), "base\n").expect("the base file is written");
  assert!(Command::new("git").arg("-C").arg(&repo).args(["add", "."]).status().unwrap().success());
  assert!(Command::new("git").arg("-C").arg(&repo).args(["commit", "-q", "-m", "base"]).status().unwrap().success());
  assert!(
    Command::new("git")
      .arg("-C")
      .arg(&repo)
      .args(["remote", "add", "origin", origin.to_str().expect("the path is UTF-8")])
      .status()
      .unwrap()
      .success()
  );
  assert!(
    Command::new("git").arg("-C").arg(&repo).args(["push", "-q", "-u", "origin", "main"]).status().unwrap().success()
  );
  if branch != "main" {
    assert!(Command::new("git").arg("-C").arg(&repo).args(["switch", "-q", "-c", branch]).status().unwrap().success());
  }
  repo
}

/// Commits with the identity passed on the command line: a clone has no `user.*` config of its own,
/// and a CI runner has no identity git can auto-detect.
fn commit(repo: &Path, file: &str, content: &str) {
  fs::write(repo.join(file), content).expect("the file is written");
  assert!(Command::new("git").arg("-C").arg(repo).args(["add", "."]).status().unwrap().success());
  assert!(
    Command::new("git")
      .arg("-C")
      .arg(repo)
      .args(["-c", "user.name=Synthetic", "-c", "user.email=synthetic@example.test"])
      .args(["commit", "-q", "-m", file])
      .status()
      .unwrap()
      .success()
  );
}

fn head(repo: &Path) -> String {
  String::from_utf8(Command::new("git").arg("-C").arg(repo).args(["rev-parse", "HEAD"]).output().unwrap().stdout)
    .expect("the sha is UTF-8")
    .trim()
    .to_string()
}

/// A profile home whose credentials file holds `secret` as the `planted.api_key` leaf.
fn planted_home(root: &Path, secret: &str) -> PathBuf {
  let home = root.join("home");
  fs::create_dir(&home).expect("the profile home is created");
  fs::write(home.join("credentials.yaml"), format!("planted:\n  api_key: {secret}\n"))
    .expect("the credentials file is written");
  home
}

/// One commit on the checked-out branch whose message is *message*.
fn commit_with_message(repo: &Path, file: &str, content: &str, message: &str) {
  fs::write(repo.join(file), content).expect("the file is written");
  assert!(Command::new("git").arg("-C").arg(repo).args(["add", "."]).status().unwrap().success());
  assert!(
    Command::new("git")
      .arg("-C")
      .arg(repo)
      .args(["-c", "user.name=Synthetic", "-c", "user.email=synthetic@example.test"])
      .args(["commit", "-q", "-m", message])
      .status()
      .unwrap()
      .success()
  );
}

async fn fetch_main(repo: &Path) {
  assert!(git::git_stdout(repo, &["fetch", "origin", "main"], GIT_WRITE_TIMEOUT, "git fetch").await.0);
}

/// A landing venue over *worktree* on *branch*: the push reads only the worktree. Its GitHub origin is no CharlieBot
/// checkout's origin, so no gate reads its status and the venue names another CharlieBot repository.
fn landing_ctx(worktree: &Path, branch: &str) -> TaskLanding {
  TaskLanding {
    session_id: "synthetic-task".to_string(),
    repo: "synthetic/synthetic".to_string(),
    origin_on_github: true,
    charliebot_repo: Some("synthetic/charlie-bot".to_string()),
    status_api: github_rest::API_BASE.to_string(),
    worktree: worktree.to_path_buf(),
    repo_path: worktree.to_path_buf(),
    base_branch: "main".to_string(),
    branch_name: branch.to_string(),
    session_dir: worktree.join("session"),
    queue_program: PathBuf::from("charliebot"),
    queue_wait: land_queue::merge::QueueWait::WAKE,
    session_cgroup: SessionCgroupConfig::disabled(),
  }
}

fn git_ok(repo: &Path, args: &[&str]) {
  let output = Command::new("git").arg("-C").arg(repo).args(args).output().expect("git runs");
  assert!(output.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&output.stderr));
}

/// GitHub deletes a merged task branch on origin, but the landing's clone keeps
/// `refs/remotes/origin/<branch>` at the merged tip. The push leases against an explicitly absent ref,
/// so the rewritten branch publishes as a new branch; the implicit lease of the tracking ref would refuse
/// it as `stale info`.
#[tokio::test]
#[ignore = "integration"]
async fn a_merged_branch_absent_from_origin_publishes_its_rewrite_as_a_new_branch() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  synthetic_repo(root.path(), "main");
  let origin = root.path().join("origin.git");
  let work = root.path().join("work");
  git_ok(root.path(), &["clone", "-q", origin.to_str().unwrap(), work.to_str().unwrap()]);
  git_ok(&work, &["switch", "-q", "-c", "task1"]);
  commit(&work, "one.txt", "one\n");
  git_ok(&work, &["push", "-q", "-u", "origin", "task1"]);
  let merged_tip = head(&work);

  // GitHub deletes the branch on origin; the clone's tracking ref stays at the merged tip.
  git_ok(&origin, &["update-ref", "-d", "refs/heads/task1"]);
  let tracking = git::git_rev_parse(&work, "refs/remotes/origin/task1").await.expect("the tracking ref survives");
  assert_eq!(tracking, merged_tip);

  // A rebase rewrote the branch, as the landing's round before the push does.
  git_ok(
    &work,
    &[
      "-c",
      "user.name=Synthetic",
      "-c",
      "user.email=synthetic@example.test",
      "commit",
      "-q",
      "--amend",
      "-m",
      "rewritten",
    ],
  );
  let rewritten = head(&work);
  assert_ne!(rewritten, merged_tip);

  push_task_branch(&landing_ctx(&work, "task1"), "task1").await.expect("the absent branch publishes as a new one");
  let published = git::git_rev_parse(&origin, "refs/heads/task1").await.expect("origin holds the new branch");
  assert_eq!(published, rewritten);
}

/// With the branch still on origin, the push leases against the tip it fetched. A second landing that
/// pushes between that fetch and this push's update transaction therefore keeps its tip, and this push
/// refuses instead of overwriting it.
#[tokio::test]
#[ignore = "integration"]
async fn a_branch_moved_on_origin_after_the_fetch_still_refuses_the_push() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let repo = synthetic_repo(root.path(), "task1");
  let origin = root.path().join("origin.git");
  commit(&repo, "one.txt", "one\n");
  git_ok(&repo, &["push", "-q", "-u", "origin", "task1"]);

  // A second landing clone holds its own commit for the same branch.
  let other = root.path().join("other");
  git_ok(root.path(), &["clone", "-q", origin.to_str().unwrap(), other.to_str().unwrap()]);
  git_ok(&other, &["switch", "-q", "-c", "task1", "origin/task1"]);
  commit(&other, "two.txt", "two\n");
  let other_tip = head(&other);

  // The race: the other push lands after this push advertised the remote refs and before its update
  // transaction, so the fetched tip the lease names is no longer the remote tip.
  let hook = repo.join(".git/hooks/pre-push");
  write_executable(
    &hook,
    format!("#!/bin/sh\nunset GIT_DIR GIT_WORK_TREE\ngit -C '{}' push -q origin task1\n", other.display()),
  );

  git_ok(&repo, &["commit", "-q", "--amend", "-m", "rewritten"]);
  let error = push_task_branch(&landing_ctx(&repo, "task1"), "task1").await.expect_err("the other push stands");
  let text = format!("{error:#}");
  assert!(text.contains("NonFastForward"), "{text}");
  assert_eq!(git::git_rev_parse(&origin, "refs/heads/task1").await.expect("origin holds the branch"), other_tip);
}

#[tokio::test]
#[ignore = "integration"]
async fn a_credential_value_in_the_diff_refuses_the_landing() {
  const SECRET: &str = "fake-landing-diff-value-0001";
  let root = tempfile::tempdir().expect("temporary directory is available");
  let home = planted_home(root.path(), SECRET);
  let repo = synthetic_repo(root.path(), "feature");
  commit(&repo, "notes.txt", &format!("the key is {SECRET}\n"));
  fetch_main(&repo).await;
  let error =
    outbound_checks(&home, &repo, &repo, "feature", "origin/main", None).await.expect_err("the diff holds the value");
  let text = format!("{error:#}");
  assert!(text.contains("credentials.yaml leaf planted.api_key"), "the kind is named: {text}");
  assert!(text.contains("commit ") && text.contains(" diff"), "the field is named: {text}");
  assert!(!text.contains(SECRET), "the value never appears: {text}");
}

/// The literal check reads the files the branch changes. A literal that main already holds is not a site of this
/// landing; one that the branch adds is, and the refusal names its file and line.
#[tokio::test]
#[ignore = "integration"]
async fn a_backend_literal_the_branch_adds_refuses_the_landing_and_one_main_holds_does_not() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let home = root.path().join("home");
  let repo = synthetic_repo(root.path(), "main");
  fs::create_dir(repo.join("scripts")).expect("the scripts directory is created");
  commit(&repo, "scripts/old.sh", "model=claude-opus-5-5\n");
  assert!(Command::new("git").arg("-C").arg(&repo).args(["push", "-q", "origin", "main"]).status().unwrap().success());
  assert!(Command::new("git").arg("-C").arg(&repo).args(["switch", "-q", "-c", "feature"]).status().unwrap().success());
  commit(&repo, "notes.txt", "clean\n");
  fetch_main(&repo).await;
  backend_literal_check(&RuntimeHooks::new(), &home, &repo, "origin/main").await.expect("the branch adds no literal");

  commit(&repo, "scripts/new.sh", "model=claude-opus-5-5\n");
  let error = backend_literal_check(&RuntimeHooks::new(), &home, &repo, "origin/main")
    .await
    .expect_err("the branch adds a literal");
  let text = format!("{error:#}");
  assert!(text.contains("scripts/new.sh:1") && text.contains("claude-opus-5-5"), "{text}");
  assert!(!text.contains("old.sh"), "{text}");
}

/// The literal check also reads the memory store's entries under the profile home, which lie outside the work tree. A
/// model id in an entry refuses the landing and names the entry's line; once the entry is clean the landing passes.
#[tokio::test]
#[ignore = "integration"]
async fn a_backend_literal_in_a_memory_entry_refuses_the_landing_and_a_clean_entry_passes() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let home = root.path().join("home");
  let entry = home.join("memory/entries/integrations/gateway.md");
  let repo = synthetic_repo(root.path(), "main");
  assert!(Command::new("git").arg("-C").arg(&repo).args(["switch", "-q", "-c", "feature"]).status().unwrap().success());
  commit(&repo, "notes.txt", "clean\n");
  fetch_main(&repo).await;
  backend_literal_check(&RuntimeHooks::new(), &home, &repo, "origin/main").await.expect("no entry holds a literal");

  fs::create_dir_all(entry.parent().expect("the entry has a directory")).expect("the topic directory is created");
  fs::write(&entry, "Route calls through claude-opus-5-5.\n").expect("the entry is written");
  let error = backend_literal_check(&RuntimeHooks::new(), &home, &repo, "origin/main")
    .await
    .expect_err("the entry holds a literal");
  let text = format!("{error:#}");
  assert!(text.contains("memory/entries/integrations/gateway.md:1") && text.contains("claude-opus-5-5"), "{text}");

  fs::write(&entry, "Route calls through the gateway.\n").expect("the entry is rewritten");
  backend_literal_check(&RuntimeHooks::new(), &home, &repo, "origin/main").await.expect("a clean entry passes");
}

/// A landing that adds a literal to its work tree and holds one in a memory entry refuses once and names both sites.
#[tokio::test]
#[ignore = "integration"]
async fn a_branch_literal_and_a_memory_entry_hit_are_both_named() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let home = root.path().join("home");
  let entry = home.join("memory/entries/integrations/gateway.md");
  let repo = synthetic_repo(root.path(), "main");
  assert!(Command::new("git").arg("-C").arg(&repo).args(["switch", "-q", "-c", "feature"]).status().unwrap().success());
  fs::create_dir_all(repo.join("scripts")).expect("the scripts directory is created");
  commit(&repo, "scripts/new.sh", "model=claude-opus-5-5\n");
  fs::create_dir_all(entry.parent().expect("the entry has a directory")).expect("the topic directory is created");
  fs::write(&entry, "Route calls through claude-opus-5-5.\n").expect("the entry is written");
  fetch_main(&repo).await;
  let error = backend_literal_check(&RuntimeHooks::new(), &home, &repo, "origin/main")
    .await
    .expect_err("both sites hold a literal");
  let text = format!("{error:#}");
  assert!(text.contains("scripts/new.sh:1 model-id claude-opus-5-5"), "{text}");
  assert!(text.contains("memory-entry hit: ") && text.contains("memory/entries/integrations/gateway.md:1"), "{text}");
}

/// Writes the base's pre-land check, `dev/check-pre-land.sh`, with `body` in the checkout of `repo`, and commits it.
fn pre_land_script(repo: &Path, body: &str) {
  let path = repo.join(super::pre_land::PRE_LAND_CHECK);
  fs::create_dir_all(repo.join("dev")).expect("the dev directory is created");
  write_executable(&path, format!("#!/usr/bin/env bash\n{body}\n"));
  git_ok(repo, &["add", "."]);
  git_ok(
    repo,
    &["-c", "user.name=Synthetic", "-c", "user.email=synthetic@example.test", "commit", "-q", "-m", "pre-land check"],
  );
}

/// A pre-land check that passes unless the tree holds `probe.txt`, which stands for a module cycle the head adds.
const PRE_LAND_MARKER: &str =
  "if [ -e probe.txt ]; then\n  echo 'pre-land check failed: no_crate_has_a_module_cycle'\n  exit 1\nfi\nexit 0";

/// The sha of origin's main, read from origin.
fn origin_main(repo: &Path) -> String {
  let output = Command::new("git").arg("-C").arg(repo).args(["ls-remote", "origin", "refs/heads/main"]).output();
  let output = output.expect("git runs");
  String::from_utf8(output.stdout)
    .expect("the refs are UTF-8")
    .split_whitespace()
    .next()
    .unwrap_or_default()
    .to_string()
}

/// The first call of a landing runs the base's pre-land check on the head before any push. A failing check refuses the
/// call, names the failed test, and leaves origin's main where it was.
#[tokio::test]
#[ignore = "integration"]
async fn a_failing_pre_land_check_refuses_the_first_call_before_any_push() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let repo = synthetic_repo(root.path(), "main");
  pre_land_script(&repo, PRE_LAND_MARKER);
  git_ok(&repo, &["push", "-q", "origin", "main"]);
  let main_before = origin_main(&repo);
  git_ok(&repo, &["switch", "-q", "-c", "feature"]);
  commit(&repo, "probe.txt", "a module cycle\n");
  fetch_main(&repo).await;
  // The session's files sit outside the worktree, so the worktree holds no uncommitted change.
  let mut ctx = landing_ctx(&repo, "feature");
  ctx.session_dir = root.path().join("session");
  fs::create_dir_all(&ctx.session_dir).expect("the session directory is created");
  let home = root.path().join("home");
  fs::create_dir_all(&home).expect("the home is created");
  let error = land_in(&ctx, &RuntimeHooks::new(), &home, &LandOptions::default(), &QueueRemote::new(&repo))
    .await
    .expect_err("the failing check refuses the call");
  let text = format!("{error:#}");
  assert!(text.contains("no_crate_has_a_module_cycle"), "{text}");
  assert_eq!(origin_main(&repo), main_before, "the refused call pushed nothing");
}

/// A task branch on an older feature base, `origin/older`, that main has since passed. Main holds a model id in
/// `scripts/old.sh`; the task branch merged main into its own work, so that file reaches the branch with main's line.
fn merged_older_feature(root: &Path) -> std::path::PathBuf {
  let repo = synthetic_repo(root, "main");
  git_ok(&repo, &["switch", "-q", "-c", "older"]);
  commit(&repo, "older.txt", "older\n");
  git_ok(&repo, &["push", "-q", "-u", "origin", "older"]);
  git_ok(&repo, &["switch", "-q", "main"]);
  fs::create_dir(repo.join("scripts")).expect("the scripts directory is created");
  commit(&repo, "scripts/old.sh", "model=claude-opus-5-5\n");
  git_ok(&repo, &["push", "-q", "origin", "main"]);
  git_ok(&repo, &["switch", "-q", "-c", "feature", "origin/older"]);
  git_ok(&repo, &["merge", "-q", "--no-edit", "origin/main"]);
  commit(&repo, "notes.txt", "clean\n");
  repo
}

/// The literal main holds reaches the branch only through the merge, and the branch leaves that file as main has it:
/// the literal is no site of this landing, so the clean branch passes.
#[tokio::test]
#[ignore = "integration"]
async fn a_literal_the_default_branch_holds_is_no_site_of_a_merged_feature_landing() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let repo = merged_older_feature(root.path());
  backend_literal_check(&RuntimeHooks::new(), &root.path().join("home"), &repo, "origin/older")
    .await
    .expect("main's literal is not a site of this landing");
}

/// A literal that the branch adds on a new line is refused on that line, and main's literal is not named.
#[tokio::test]
#[ignore = "integration"]
async fn a_literal_the_branch_adds_on_a_merged_feature_landing_is_refused_on_its_line() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let repo = merged_older_feature(root.path());
  commit(&repo, "scripts/new run.sh", "echo ok\nmodel=claude-opus-5-5\n");
  let error = backend_literal_check(&RuntimeHooks::new(), &root.path().join("home"), &repo, "origin/older")
    .await
    .expect_err("the branch adds a literal");
  let text = format!("{error:#}");
  assert!(text.contains("new run.sh:2") && text.contains("claude-opus-5-5"), "{text}");
  assert!(!text.contains("old.sh"), "{text}");
}

/// The branch edits main's file without touching main's literal line, which passes. A second literal in that file is
/// refused on its own line only.
#[tokio::test]
#[ignore = "integration"]
async fn a_second_literal_in_a_file_main_holds_is_refused_on_its_own_line() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let repo = merged_older_feature(root.path());
  let home = root.path().join("home");
  commit(&repo, "scripts/old.sh", "model=claude-opus-5-5\necho done\n");
  backend_literal_check(&RuntimeHooks::new(), &home, &repo, "origin/older")
    .await
    .expect("main's literal line is not a site of this landing");

  commit(&repo, "scripts/old.sh", "model=claude-opus-5-5\necho done\nmodel=claude-haiku-5-5\n");
  let error = backend_literal_check(&RuntimeHooks::new(), &home, &repo, "origin/older")
    .await
    .expect_err("the branch adds a second literal");
  let text = format!("{error:#}");
  assert!(text.contains("old.sh:3") && text.contains("claude-haiku-5-5"), "{text}");
  assert!(!text.contains("old.sh:1"), "{text}");
}

/// The comparison base is the remote's default branch, so a remote whose default branch cannot be read fails the
/// check instead of narrowing it to the task base.
#[tokio::test]
#[ignore = "integration"]
async fn a_backend_literal_check_whose_default_branch_cannot_be_read_fails() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let repo = synthetic_repo(root.path(), "feature");
  let missing = root.path().join("missing.git");
  git_ok(&repo, &["remote", "set-url", "origin", missing.to_str().expect("the path is UTF-8")]);
  let error = backend_literal_check(&RuntimeHooks::new(), &root.path().join("home"), &repo, "origin/main")
    .await
    .expect_err("the default branch cannot be read");
  assert!(format!("{error:#}").contains("default branch"), "{error:#}");
}

#[tokio::test]
#[ignore = "integration"]
async fn a_credential_value_in_a_commit_message_refuses_the_landing() {
  const SECRET: &str = "fake-landing-message-value-0002";
  let root = tempfile::tempdir().expect("temporary directory is available");
  let home = planted_home(root.path(), SECRET);
  let repo = synthetic_repo(root.path(), "feature");
  commit_with_message(&repo, "notes.txt", "clean\n", &format!("notes {SECRET}"));
  fetch_main(&repo).await;
  let error = outbound_checks(&home, &repo, &repo, "feature", "origin/main", None)
    .await
    .expect_err("the message holds the value");
  let text = format!("{error:#}");
  assert!(text.contains("credentials.yaml leaf planted.api_key"), "the kind is named: {text}");
  assert!(text.contains(" message"), "the field is named: {text}");
  assert!(!text.contains(SECRET), "the value never appears: {text}");
}

#[tokio::test]
#[ignore = "integration"]
async fn a_credential_value_in_the_pr_body_refuses_before_the_pr_is_created() {
  const SECRET: &str = "fake-landing-body-value-0003";
  let root = tempfile::tempdir().expect("temporary directory is available");
  let home = planted_home(root.path(), SECRET);
  let repo = synthetic_repo(root.path(), "feature");
  commit(&repo, "notes.txt", "clean\n");
  fetch_main(&repo).await;
  let text = ResolvedPrText { title: "Clean title".to_string(), body: format!("Evidence with {SECRET}\n") };
  let error = outbound_checks(&home, &repo, &repo, "feature", "origin/main", Some(&text))
    .await
    .expect_err("the body holds the value");
  let message = format!("{error:#}");
  assert!(message.contains("PR body"), "the field is named: {message}");
  assert!(!message.contains(SECRET), "the value never appears: {message}");
}

#[tokio::test]
#[ignore = "integration"]
async fn a_refused_pr_body_stops_the_landing_before_the_branch_is_rebased() {
  // Main moves after the branch point, so the landing's rebase would rewrite the head. The body holds the value: the
  // refusal names the field, and the head and origin keep what the session pushed.
  const SECRET: &str = "fake-landing-body-value-0031";
  let root = tempfile::tempdir().expect("temporary directory is available");
  let home = planted_home(root.path(), SECRET);
  let repo = gated_repo(root.path(), "feature");
  commit(&repo, "notes.txt", "clean\n");
  git_ok(&repo, &["push", "-q", "-u", "origin", "feature"]);
  move_origin_main(root.path(), "main-work", "elsewhere.txt", "main side\n");
  fetch_main(&repo).await;
  let head_before = head(&repo);
  let origin = root.path().join("origin.git");
  let feature_before = git_output(&origin, &["rev-parse", "refs/heads/feature"]);
  let mut ctx = landing_ctx(&repo, "feature");
  ctx.session_dir = root.path().join("session");
  fs::create_dir_all(&ctx.session_dir).expect("the session directory is created");
  let options = LandOptions {
    title: Some("Clean title".to_string()),
    body: Some(format!("Evidence with {SECRET}\n")),
    ..LandOptions::default()
  };
  let error = land_in(&ctx, &RuntimeHooks::new(), &home, &options, &QueueRemote::new(&repo))
    .await
    .expect_err("the body holds the value");
  let text = format!("{error:#}");
  assert!(text.contains("PR body"), "the field is named: {text}");
  assert!(!text.contains(SECRET), "the value never appears: {text}");
  assert_eq!(head(&repo), head_before, "the refused body leaves the head as the session made it");
  assert_eq!(git_output(&origin, &["rev-parse", "refs/heads/feature"]), feature_before, "origin keeps its branch");
}

#[tokio::test]
#[ignore = "integration"]
async fn a_clean_branch_passes_and_a_value_under_the_minimum_length_passes() {
  // Eleven characters: below the scanner's minimum, so the same value in the diff is not a credential.
  const SHORT: &str = "fake-short1";
  let root = tempfile::tempdir().expect("temporary directory is available");
  let home = planted_home(root.path(), SHORT);
  let repo = synthetic_repo(root.path(), "feature");
  commit(&repo, "notes.txt", &format!("the short value {SHORT} is not a credential\n"));
  fetch_main(&repo).await;
  let text = ResolvedPrText { title: "Clean title".to_string(), body: "Evidence.\n".to_string() };
  outbound_checks(&home, &repo, &repo, "feature", "origin/main", Some(&text)).await.expect("the check passes");
}

#[tokio::test]
#[ignore = "integration"]
async fn a_pr_body_with_a_session_view_line_passes_the_landing_check() {
  // A fake session id: the landing's check reads only credential values, so the View line of a session page passes.
  const SESSION_ID: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
  let root = tempfile::tempdir().expect("temporary directory is available");
  let home = planted_home(root.path(), "fake-landing-view-value-0006");
  let repo = synthetic_repo(root.path(), "feature");
  commit(&repo, "notes.txt", "clean\n");
  fetch_main(&repo).await;
  let text = ResolvedPrText {
    title: "Clean title".to_string(),
    body: format!("## Evidence\nbefore and after.\n\nView: /?session={SESSION_ID}\n"),
  };
  outbound_checks(&home, &repo, &repo, "feature", "origin/main", Some(&text)).await.expect("the check passes");
}

/// A profile home whose credentials file holds both a non-secret leaf and a secret leaf, so each side of the skip
/// runs against the same file.
fn home_with_leaves(root: &Path, model: &str, secret: &str) -> PathBuf {
  let home = root.join("home");
  fs::create_dir(&home).expect("the profile home is created");
  fs::write(home.join("credentials.yaml"), format!("gemini:\n  model: {model}\nplanted:\n  api_key: {secret}\n"))
    .expect("the credentials file is written");
  home
}

#[tokio::test]
#[ignore = "integration"]
async fn a_diff_that_quotes_a_non_secret_leaf_passes_the_credential_check() {
  const MODEL: &str = "fake-model-name-0005";
  let root = tempfile::tempdir().expect("temporary directory is available");
  let home = home_with_leaves(root.path(), MODEL, "fake-landing-secret-0005");
  let repo = synthetic_repo(root.path(), "feature");
  commit(&repo, "notes.txt", &format!("the model is {MODEL}\n"));
  fetch_main(&repo).await;
  outbound_checks(&home, &repo, &repo, "feature", "origin/main", None)
    .await
    .expect("the model name is not a credential");
}

#[tokio::test]
#[ignore = "integration"]
async fn a_secret_leaf_beside_a_non_secret_leaf_refuses_the_landing() {
  const SECRET: &str = "fake-landing-secret-0006";
  let root = tempfile::tempdir().expect("temporary directory is available");
  let home = home_with_leaves(root.path(), "fake-model-name-0006", SECRET);
  let repo = synthetic_repo(root.path(), "feature");
  commit(&repo, "notes.txt", &format!("the key is {SECRET}\n"));
  fetch_main(&repo).await;
  let error =
    outbound_checks(&home, &repo, &repo, "feature", "origin/main", None).await.expect_err("the secret leaf refuses");
  let text = format!("{error:#}");
  assert!(text.contains("credentials.yaml leaf planted.api_key"), "the kind is named: {text}");
  assert!(!text.contains(SECRET), "the value never appears: {text}");
}

#[tokio::test]
#[ignore = "integration"]
async fn a_credentials_file_that_cannot_be_parsed_refuses_the_landing() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let home = root.path().join("home");
  fs::create_dir(&home).expect("the profile home is created");
  fs::write(home.join("credentials.yaml"), "planted:\n  - listed-value-not-readable\n")
    .expect("the credentials file is written");
  let repo = synthetic_repo(root.path(), "feature");
  commit(&repo, "notes.txt", "clean\n");
  fetch_main(&repo).await;
  let error =
    outbound_checks(&home, &repo, &repo, "feature", "origin/main", None).await.expect_err("the file does not parse");
  let text = format!("{error:#}");
  assert!(text.contains("could not read the credential values"), "the refusal is named: {text}");
  assert!(!text.contains("listed-value-not-readable"), "the content never appears: {text}");
}

#[tokio::test]
#[ignore = "integration"]
async fn a_rebase_conflict_aborts_and_leaves_the_branch_untouched() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let repo = synthetic_repo(root.path(), "feature");
  commit(&repo, "shared.txt", "feature side\n");
  assert!(
    Command::new("git").arg("-C").arg(&repo).args(["push", "-q", "origin", "feature"]).status().unwrap().success()
  );
  // Main moves onto the same file on origin, so the branch's rebase cannot apply.
  let main_work = root.path().join("main-work");
  let clone = Command::new("git")
    .args(["clone", root.path().join("origin.git").to_str().unwrap(), main_work.to_str().unwrap()])
    .output()
    .expect("git clone runs");
  assert!(clone.status.success(), "git clone failed: {}", String::from_utf8_lossy(&clone.stderr));
  commit(&main_work, "shared.txt", "main side\n");
  assert!(
    Command::new("git").arg("-C").arg(&main_work).args(["push", "-q", "origin", "main"]).status().unwrap().success()
  );

  let before = head(&repo);
  assert!(git::git_stdout(&repo, &["fetch", "origin", "main"], GIT_WRITE_TIMEOUT, "git fetch").await.0);
  let step = rebase_onto_base(&repo, "origin/main").await.expect("the rebase step resolves");
  assert_eq!(step, RebaseStep::Conflict);
  abort_rebase(&repo).await;
  assert_eq!(head(&repo), before);
}

fn git_output(repo: &Path, args: &[&str]) -> String {
  let output = Command::new("git").arg("-C").arg(repo).args(args).output().expect("git runs");
  assert!(output.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&output.stderr));
  String::from_utf8(output.stdout).expect("git prints UTF-8").trim().to_string()
}

/// Commits `file` on origin's main from a fresh clone named `name` under `root`, and pushes it: the base moves on
/// origin the way another landing moves it.
fn move_origin_main(root: &Path, name: &str, file: &str, content: &str) {
  let work = root.join(name);
  let origin = root.join("origin.git");
  git_ok(
    root,
    &[
      "clone",
      "-q",
      origin.to_str().expect("the origin path is UTF-8"),
      work.to_str().expect("the work path is UTF-8"),
    ],
  );
  commit(&work, file, content);
  git_ok(&work, &["push", "-q", "origin", "main"]);
}

/// The tree `git merge --squash <branch>` gives on top of `base`, in a scratch clone of origin: the tree that a
/// landing's squash commit must carry.
fn merge_squash_tree(root: &Path, base: &str, branch: &str) -> String {
  let oracle = root.join("oracle");
  let origin = root.join("origin.git");
  git_ok(
    root,
    &[
      "clone",
      "-q",
      origin.to_str().expect("the origin path is UTF-8"),
      oracle.to_str().expect("the oracle path is UTF-8"),
    ],
  );
  git_ok(&oracle, &["config", "user.name", "Synthetic"]);
  git_ok(&oracle, &["config", "user.email", "synthetic@example.test"]);
  git_ok(&oracle, &["switch", "-q", "--detach", base]);
  git_ok(&oracle, &["merge", "-q", "--squash", branch]);
  git_output(&oracle, &["write-tree"])
}

/// A feature branch that merged origin's main, then origin's main moved past that merge on `file`.
#[tokio::test]
#[ignore = "integration"]
async fn a_merged_branch_whose_base_moved_lands_as_one_commit_on_the_base() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let repo = synthetic_repo(root.path(), "feature");
  commit(&repo, "feature.txt", "feature side\n");
  move_origin_main(root.path(), "main-one", "main-one.txt", "main one\n");
  git_ok(&repo, &["fetch", "-q", "origin", "main"]);
  git_ok(&repo, &["merge", "-q", "--no-edit", "origin/main"]);
  git_ok(&repo, &["push", "-q", "origin", "feature"]);
  move_origin_main(root.path(), "main-two", "main-two.txt", "main two\n");
  git_ok(&repo, &["fetch", "-q", "origin", "main"]);
  let new_base = git_output(&repo, &["rev-parse", "origin/main"]);
  let expected_tree = merge_squash_tree(root.path(), "origin/main", "origin/feature");

  rebase_onto_base(&repo, "origin/main").await.expect("the rebase step accepts a branch that holds a merge");
  squash::squash_landing(&landing_ctx(&repo, "feature"), "main", &LandOptions::default())
    .await
    .expect("the squash lands the merged branch on the moved base");

  assert_eq!(git_output(&repo, &["rev-parse", "HEAD^"]), new_base);
  assert_eq!(git_output(&repo, &["rev-parse", "HEAD^{tree}"]), expected_tree);
  assert_eq!(git_output(&repo, &["rev-list", "--count", "origin/main..HEAD"]), "1");
  assert_eq!(git_output(&repo, &["rev-list", "--merges", "origin/main..HEAD"]), "");
  git_ok(&repo, &["push", "-q", "origin", "HEAD:main"]);
  assert_eq!(git_output(&root.path().join("origin.git"), &["rev-parse", "main^{tree}"]), expected_tree);
}

/// A feature branch that merged origin's main, then origin's main moved on with a commit to the same file.
#[tokio::test]
#[ignore = "integration"]
async fn a_merged_branch_whose_base_moved_onto_its_file_refuses_and_names_the_file() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let repo = synthetic_repo(root.path(), "feature");
  commit(&repo, "shared.txt", "feature side\n");
  move_origin_main(root.path(), "main-one", "main-one.txt", "main one\n");
  git_ok(&repo, &["fetch", "-q", "origin", "main"]);
  git_ok(&repo, &["merge", "-q", "--no-edit", "origin/main"]);
  git_ok(&repo, &["push", "-q", "origin", "feature"]);
  move_origin_main(root.path(), "main-two", "shared.txt", "main side\n");
  git_ok(&repo, &["fetch", "-q", "origin", "main"]);
  let origin = root.path().join("origin.git");
  let main_before = git_output(&origin, &["rev-parse", "main"]);
  let head_before = head(&repo);

  rebase_onto_base(&repo, "origin/main").await.expect("the rebase step accepts a branch that holds a merge");
  let error = squash::squash_landing(&landing_ctx(&repo, "feature"), "main", &LandOptions::default())
    .await
    .expect_err("a merge that conflicts refuses the landing");

  let message = format!("{error:#}");
  assert!(message.contains("shared.txt"), "the refusal names the conflicting file: {message}");
  assert_eq!(head(&repo), head_before);
  assert_eq!(git_output(&origin, &["rev-parse", "main"]), main_before);
}

/// A feature branch that merged origin's main while main had not moved past it: the branch keeps its merge.
#[tokio::test]
#[ignore = "integration"]
async fn a_merged_branch_whose_base_has_not_moved_keeps_its_history() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let repo = synthetic_repo(root.path(), "feature");
  commit(&repo, "feature.txt", "feature side\n");
  move_origin_main(root.path(), "main-one", "main-one.txt", "main one\n");
  git_ok(&repo, &["fetch", "-q", "origin", "main"]);
  git_ok(&repo, &["merge", "-q", "--no-edit", "origin/main"]);
  let before = head(&repo);

  rebase_onto_base(&repo, "origin/main").await.expect("a branch that holds the base's tip is not rebased");
  squash::squash_landing(&landing_ctx(&repo, "feature"), "main", &LandOptions::default())
    .await
    .expect("a branch whose base has not moved keeps its merge");

  assert_eq!(head(&repo), before);
}

/// The title and body of a landing of the feature branch, which has several commits and so needs both.
fn squash_options() -> LandOptions {
  LandOptions { title: Some("feature".to_string()), body: Some("the feature".to_string()), ..LandOptions::default() }
}

/// A branch of several commits that main has moved past, with main's change to a file the branch never touched. The
/// squash keeps that change: its parent is main, and its tree holds main's file next to the branch's own files.
#[tokio::test]
#[ignore = "integration"]
async fn a_squash_of_a_branch_behind_main_keeps_main_change_to_a_file_the_branch_never_touched() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let repo = synthetic_repo(root.path(), "feature");
  commit(&repo, "feature-one.txt", "one\n");
  commit(&repo, "feature-two.txt", "two\n");
  move_origin_main(root.path(), "main-one", "main-one.txt", "main one\n");
  fetch_main(&repo).await;
  let new_base = git_output(&repo, &["rev-parse", "origin/main"]);

  squash::squash_landing(&landing_ctx(&repo, "feature"), "main", &squash_options())
    .await
    .expect("the squash lands the branch on the moved base");

  assert_eq!(git_output(&repo, &["rev-parse", "HEAD^"]), new_base, "the squash commit's parent is main");
  assert_eq!(git_output(&repo, &["show", "HEAD:main-one.txt"]), "main one", "main's change survives the squash");
  assert_eq!(
    git_output(&repo, &["diff", "--name-only", "origin/main", "HEAD"]),
    "feature-one.txt\nfeature-two.txt",
    "the squash changes only the branch's own files"
  );
}

/// A squash landing moves the branch's head to the squash commit, and the branch's reflog records that move. The run
/// made the branch's commits, so the squash commit is the run's own landed commit, and the branch still counts it.
#[tokio::test]
#[ignore = "integration"]
async fn a_squash_landing_leaves_the_branch_one_commit_of_its_own() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let repo = synthetic_repo(root.path(), "feature");
  commit(&repo, "feature-one.txt", "one\n");
  commit(&repo, "feature-two.txt", "two\n");
  fetch_main(&repo).await;

  squash::squash_landing(&landing_ctx(&repo, "feature"), "main", &squash_options())
    .await
    .expect("the squash lands the branch");

  let tip = head(&repo);
  let own =
    crate::work_branch::own_commits(&repo, "feature", &tip, "origin/main").await.expect("the own commits are read");
  assert_eq!(own.count, 1, "the squash commit is the run's own landed commit");
  assert!(!own.reset, "a squash is not a reset that dropped the run's commits");
}

/// The race of a landing in one repository: the rebase decision reads main at the branch's base, then another landing
/// pushes main and moves the shared `origin/main` before the squash reads it. The squash must not commit the branch's
/// own tree on the moved main, since that reverts main's change to a file the branch never touched.
#[tokio::test]
#[ignore = "integration"]
async fn a_squash_whose_base_moves_after_the_rebase_decision_keeps_main_change() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let repo = synthetic_repo(root.path(), "feature");
  commit(&repo, "feature-one.txt", "one\n");
  commit(&repo, "feature-two.txt", "two\n");
  fetch_main(&repo).await;
  let step = rebase_onto_base(&repo, "origin/main").await.expect("the rebase step resolves");
  assert_eq!(step, RebaseStep::UpToDate, "the branch holds main's tip when it decides");
  move_origin_main(root.path(), "main-one", "main-one.txt", "main one\n");
  fetch_main(&repo).await;
  let new_base = git_output(&repo, &["rev-parse", "origin/main"]);

  squash::squash_landing(&landing_ctx(&repo, "feature"), "main", &squash_options())
    .await
    .expect("the squash lands the branch on the moved base");

  assert_eq!(git_output(&repo, &["rev-parse", "HEAD^"]), new_base, "the squash commit's parent is main");
  assert_eq!(git_output(&repo, &["show", "HEAD:main-one.txt"]), "main one", "main's change survives the squash");
  assert_eq!(
    git_output(&repo, &["diff", "--name-only", "origin/main", "HEAD"]),
    "feature-one.txt\nfeature-two.txt",
    "the squash changes only the branch's own files"
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn the_gate_reads_the_default_branch_workflows_and_the_heads_list() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let repo = synthetic_repo(root.path(), "main");
  // No workflows at all: the no-CI repository case.
  assert!(matches!(
    gate_applicability(&repo, &repo, "main", &head(&repo)).await.unwrap(),
    GateApplicability::NotApplicable
  ));
  // A workflow without a pull_request trigger stays outside the gate.
  fs::create_dir_all(repo.join(".github/workflows")).expect("the workflows directory is created");
  fs::write(repo.join(".github/workflows/nightly.yml"), "on:\n  schedule:\n    - cron: '0 3 * * *'\njobs: {}\n")
    .expect("the workflow is written");
  assert!(Command::new("git").arg("-C").arg(&repo).args(["add", "."]).status().unwrap().success());
  assert!(Command::new("git").arg("-C").arg(&repo).args(["commit", "-q", "-m", "nightly"]).status().unwrap().success());
  assert!(Command::new("git").arg("-C").arg(&repo).args(["push", "-q", "origin", "main"]).status().unwrap().success());
  assert!(matches!(
    gate_applicability(&repo, &repo, "main", &head(&repo)).await.unwrap(),
    GateApplicability::NotApplicable
  ));
  // A pull_request workflow on the default branch alone does not hold a head that lacks the required list.
  fs::write(
    repo.join(".github/workflows/ci.yml"),
    "on:\n  pull_request:\n  push:\n    branches:\n      - main\njobs: {}\n",
  )
  .expect("the workflow is written");
  assert!(Command::new("git").arg("-C").arg(&repo).args(["add", "."]).status().unwrap().success());
  assert!(Command::new("git").arg("-C").arg(&repo).args(["commit", "-q", "-m", "ci"]).status().unwrap().success());
  assert!(Command::new("git").arg("-C").arg(&repo).args(["push", "-q", "origin", "main"]).status().unwrap().success());
  assert!(matches!(
    gate_applicability(&repo, &repo, "main", &head(&repo)).await.unwrap(),
    GateApplicability::NotApplicable
  ));
  // The head that holds the list is held by the gate on the default branch; a non-default base is not.
  fs::create_dir_all(repo.join("dev")).expect("the dev directory is created");
  fs::write(repo.join("dev/required-checks.txt"), "rust-test\n").expect("the required list is written");
  assert!(Command::new("git").arg("-C").arg(&repo).args(["add", "."]).status().unwrap().success());
  assert!(Command::new("git").arg("-C").arg(&repo).args(["commit", "-q", "-m", "list"]).status().unwrap().success());
  assert!(Command::new("git").arg("-C").arg(&repo).args(["push", "-q", "origin", "main"]).status().unwrap().success());
  assert!(matches!(gate_applicability(&repo, &repo, "main", &head(&repo)).await.unwrap(), GateApplicability::Applies));
  assert!(matches!(
    gate_applicability(&repo, &repo, "other", &head(&repo)).await.unwrap(),
    GateApplicability::NotApplicable
  ));
}

// ---- the declared-scanner checks: the base ref's own tree decides ----

/// A synthetic repository whose `origin/main` declares `dev/check-skills-host-leak.sh`, checked out on
/// *branch* for the task's commits.
fn declared_repo(root: &Path, branch: &str) -> std::path::PathBuf {
  let repo = synthetic_repo(root, "main");
  fs::create_dir_all(repo.join("dev")).expect("the dev directory is created");
  fs::write(repo.join("dev/check-skills-host-leak.sh"), "# the leak scanner declaration\n")
    .expect("the scanner declaration is written");
  assert!(Command::new("git").arg("-C").arg(&repo).args(["add", "dev"]).status().unwrap().success());
  assert!(
    Command::new("git")
      .arg("-C")
      .arg(&repo)
      .args(["commit", "-q", "-m", "the scanner declaration"])
      .status()
      .unwrap()
      .success()
  );
  assert!(Command::new("git").arg("-C").arg(&repo).args(["push", "-q", "origin", "main"]).status().unwrap().success());
  assert!(Command::new("git").arg("-C").arg(&repo).args(["switch", "-q", "-c", branch]).status().unwrap().success());
  repo
}

/// A profile home with a credentials leaf and a local leak-patterns file holding `patterns`.
fn home_with_patterns(root: &Path, secret: &str, patterns: &str) -> PathBuf {
  let home = planted_home(root, secret);
  fs::write(home.join("skills_leak_patterns.local.txt"), patterns).expect("the pattern file is written");
  home
}

/// Commits a `*.gz` file whose decompressed content is `content`.
fn commit_gz(repo: &Path, file: &str, content: &[u8]) {
  use std::io::Write as _;
  let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
  encoder.write_all(content).expect("the content compresses");
  let bytes = encoder.finish().expect("the gzip stream finishes");
  fs::write(repo.join(file), bytes).expect("the gz file is written");
  assert!(Command::new("git").arg("-C").arg(repo).args(["add", "."]).status().unwrap().success());
  assert!(
    Command::new("git")
      .arg("-C")
      .arg(repo)
      .args(["-c", "user.name=Synthetic", "-c", "user.email=synthetic@example.test"])
      .args(["commit", "-q", "-m", file])
      .status()
      .unwrap()
      .success()
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn a_local_pattern_in_the_diff_refuses_a_declared_landing() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let home = home_with_patterns(root.path(), "fake-landing-secret-0010", "fictionalmarker\n");
  let repo = declared_repo(root.path(), "feature");
  commit(&repo, "notes.txt", "the notes carry fictionalmarker\n");
  fetch_main(&repo).await;
  let error =
    outbound_checks(&home, &repo, &repo, "feature", "origin/main", None).await.expect_err("the diff holds the pattern");
  let text = format!("{error:#}");
  assert!(text.contains("Leak hit in commit") && text.contains(" diff"), "the field is named: {text}");
}

#[tokio::test]
#[ignore = "integration"]
async fn a_local_pattern_in_a_commit_message_refuses_a_declared_landing() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let home = home_with_patterns(root.path(), "fake-landing-secret-0011", "fictionalmarker\n");
  let repo = declared_repo(root.path(), "feature");
  commit_with_message(&repo, "notes.txt", "clean\n", "notes on fictionalmarker");
  fetch_main(&repo).await;
  let error = outbound_checks(&home, &repo, &repo, "feature", "origin/main", None)
    .await
    .expect_err("the message holds the pattern");
  assert!(format!("{error:#}").contains("message"), "{}", format!("{error:#}"));
}

#[tokio::test]
#[ignore = "integration"]
async fn a_local_pattern_in_a_gz_blob_refuses_a_declared_landing() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let home = home_with_patterns(root.path(), "fake-landing-secret-0012", "fictionalmarker\n");
  let repo = declared_repo(root.path(), "feature");
  commit_gz(&repo, "fixture.gz", b"compressed fictionalmarker content\n");
  fetch_main(&repo).await;
  let error =
    outbound_checks(&home, &repo, &repo, "feature", "origin/main", None).await.expect_err("the blob holds the pattern");
  assert!(format!("{error:#}").contains("fixture.gz"), "{}", format!("{error:#}"));
}

#[tokio::test]
#[ignore = "integration"]
async fn a_local_pattern_in_the_branch_name_refuses_a_declared_landing() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let home = home_with_patterns(root.path(), "fake-landing-secret-0013", "fictionalmarker\n");
  let repo = declared_repo(root.path(), "feature-fictionalmarker");
  commit(&repo, "notes.txt", "clean\n");
  fetch_main(&repo).await;
  let error = outbound_checks(&home, &repo, &repo, "feature-fictionalmarker", "origin/main", None)
    .await
    .expect_err("the branch name holds the pattern");
  assert!(format!("{error:#}").contains("branch name"), "{}", format!("{error:#}"));
}

#[tokio::test]
#[ignore = "integration"]
async fn a_local_pattern_in_the_pr_text_refuses_a_declared_landing() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let home = home_with_patterns(root.path(), "fake-landing-secret-0014", "fictionalmarker\n");
  let repo = declared_repo(root.path(), "feature");
  commit(&repo, "notes.txt", "clean\n");
  fetch_main(&repo).await;
  let text = ResolvedPrText { title: "the fictionalmarker title".to_string(), body: "Evidence.\n".to_string() };
  let error = outbound_checks(&home, &repo, &repo, "feature", "origin/main", Some(&text))
    .await
    .expect_err("the PR title holds the pattern");
  assert!(format!("{error:#}").contains("PR title"), "{}", format!("{error:#}"));
  let text = ResolvedPrText { title: "Clean".to_string(), body: "Evidence on fictionalmarker.\n".to_string() };
  let error = outbound_checks(&home, &repo, &repo, "feature", "origin/main", Some(&text))
    .await
    .expect_err("the PR body holds the pattern");
  assert!(format!("{error:#}").contains("PR body"), "{}", format!("{error:#}"));
}

#[tokio::test]
#[ignore = "integration"]
async fn a_generic_leak_in_a_touched_doc_refuses_a_declared_landing() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let home = home_with_patterns(root.path(), "fake-landing-secret-0015", "fictionalmarker\n");
  let repo = declared_repo(root.path(), "feature");
  fs::create_dir_all(repo.join("skills/demo")).expect("the skill directory is created");
  commit_with_message(&repo, "skills/demo/notes.md", "see /home/someone/notes\n", "the doc");
  fetch_main(&repo).await;
  let error = outbound_checks(&home, &repo, &repo, "feature", "origin/main", None)
    .await
    .expect_err("the touched doc holds a generic leak");
  assert!(format!("{error:#}").contains("doc skills/demo/notes.md"), "{}", format!("{error:#}"));
}

#[tokio::test]
#[ignore = "integration"]
async fn a_declared_landing_refuses_a_missing_or_empty_pattern_file() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  // No pattern file at all: the required local patterns cannot be loaded.
  let home = planted_home(root.path(), "fake-landing-secret-0016");
  let repo = declared_repo(root.path(), "feature");
  commit(&repo, "notes.txt", "clean\n");
  fetch_main(&repo).await;
  let error = outbound_checks(&home, &repo, &repo, "feature", "origin/main", None)
    .await
    .expect_err("the missing pattern file refuses");
  assert!(format!("{error:#}").contains("exit 2"), "{}", format!("{error:#}"));

  // A comments-only file holds no pattern: the refusal is the same.
  fs::write(home.join("skills_leak_patterns.local.txt"), "# only comments\n").expect("the pattern file is written");
  let error = outbound_checks(&home, &repo, &repo, "feature", "origin/main", None)
    .await
    .expect_err("the empty pattern file refuses");
  assert!(format!("{error:#}").contains("exit 2"), "{}", format!("{error:#}"));
}

#[tokio::test]
#[ignore = "integration"]
async fn a_declared_landing_refuses_a_stale_hooks_path() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let home = home_with_patterns(root.path(), "fake-landing-secret-0017", "fictionalmarker\n");
  let repo = declared_repo(root.path(), "feature");
  commit(&repo, "notes.txt", "clean\n");
  fetch_main(&repo).await;
  // The checkout pins a hooks directory that is gone: every push would skip the hooks.
  assert!(
    Command::new("git")
      .arg("-C")
      .arg(&repo)
      .args(["config", "core.hooksPath", "/nonexistent/hooks"])
      .status()
      .unwrap()
      .success()
  );
  let error = outbound_checks(&home, &repo, &repo, "feature", "origin/main", None)
    .await
    .expect_err("the stale hooks path refuses");
  assert!(format!("{error:#}").contains("core.hooksPath"), "{}", format!("{error:#}"));
}

#[tokio::test]
#[ignore = "integration"]
async fn a_clean_declared_landing_passes() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let home = home_with_patterns(root.path(), "fake-landing-secret-0018", "fictionalmarker\n");
  let repo = declared_repo(root.path(), "feature");
  commit(&repo, "notes.txt", "clean notes\n");
  fetch_main(&repo).await;
  let text = ResolvedPrText {
    title: "Clean title".to_string(),
    body: "Evidence.\n\nView: /diff?session=aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee\n".to_string(),
  };
  outbound_checks(&home, &repo, &repo, "feature", "origin/main", Some(&text)).await.expect("the declared checks pass");
}

#[tokio::test]
#[ignore = "integration"]
async fn an_undeclared_repo_keeps_only_the_credential_checks() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  // A repository whose base declares no scanner: the local patterns are never required or applied, so the
  // same text that would refuse a declared landing lands here — the private repo's own names stay private.
  let home = planted_home(root.path(), "fake-landing-secret-0019");
  let repo = synthetic_repo(root.path(), "feature");
  commit_with_message(&repo, "notes.txt", "the notes carry fictionalmarker\n", "notes on fictionalmarker");
  fetch_main(&repo).await;
  let text = ResolvedPrText { title: "fictionalmarker title".to_string(), body: "Evidence.\n".to_string() };
  outbound_checks(&home, &repo, &repo, "feature-fictionalmarker", "origin/main", Some(&text))
    .await
    .expect("the undeclared landing skips the pattern checks");
}

#[tokio::test]
#[ignore = "integration"]
async fn a_corrupt_gz_blob_refuses_the_check() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let home = home_with_patterns(root.path(), "fake-landing-secret-0020", "fictionalmarker\n");
  let repo = declared_repo(root.path(), "feature");
  fs::write(repo.join("fixture.gz"), b"not a gzip member").expect("the corrupt gz is written");
  assert!(Command::new("git").arg("-C").arg(&repo).args(["add", "."]).status().unwrap().success());
  assert!(
    Command::new("git").arg("-C").arg(&repo).args(["commit", "-q", "-m", "the fixture"]).status().unwrap().success()
  );
  fetch_main(&repo).await;
  let error =
    outbound_checks(&home, &repo, &repo, "feature", "origin/main", None).await.expect_err("the corrupt blob refuses");
  assert!(format!("{error:#}").contains("decompress"), "{}", format!("{error:#}"));
}
// -- the landing queue over a real bare origin --

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use charliebot_store::run_records::RunKind;
use serde_json::json;

use crate::test_fixtures;

static MANUAL_MOVES: AtomicU64 = AtomicU64::new(0);

/// A repository whose base branch declares a pull_request workflow, so the CI gate applies, checked out on
/// *branch*.
fn gated_repo(root: &Path, branch: &str) -> PathBuf {
  gated_repo_listing(root, branch, Some("rust-test\nLint\n"))
}

/// A `gated_repo` whose base holds `required` as its dev/required-checks.txt, or no list when `required` is `None`.
fn gated_repo_listing(root: &Path, branch: &str, required: Option<&str>) -> PathBuf {
  let repo = synthetic_queue_repo(root, "main");
  fs::create_dir_all(repo.join(".github/workflows")).expect("the workflows directory is created");
  if let Some(required) = required {
    fs::create_dir_all(repo.join("dev")).expect("the dev directory is created");
    fs::write(repo.join("dev/required-checks.txt"), required).expect("the required list is written");
  }
  fs::write(
    repo.join(".github/workflows/ci.yml"),
    "on:\n  pull_request:\n  push:\n    branches:\n      - main\njobs:\n  rust-test: {}\n  lint:\n    name: Lint\n",
  )
  .expect("the workflow is written");
  git_ok(&repo, &["add", "."]);
  git_ok(
    &repo,
    &["-c", "user.name=Synthetic", "-c", "user.email=synthetic@example.test", "commit", "-q", "-m", "workflow"],
  );
  git_ok(&repo, &["push", "-q", "origin", "main"]);
  if branch != "main" {
    git_ok(&repo, &["switch", "-q", "-c", branch]);
  }
  repo
}

/// One task's clone of the synthetic origin, on its own branch, with one commit pushed.
fn task_clone(root: &Path, name: &str) -> PathBuf {
  let origin = root.join("origin.git");
  let work = root.join(name);
  git_ok(
    root,
    &[
      "clone",
      "-q",
      origin.to_str().expect("the origin path is UTF-8"),
      work.to_str().expect("the work path is UTF-8"),
    ],
  );
  git_ok(&work, &["switch", "-q", "-c", name]);
  // The landing rebases in this clone, and a host without a global git identity has no committer for it.
  git_ok(&work, &["config", "user.name", "Synthetic"]);
  git_ok(&work, &["config", "user.email", "synthetic@example.test"]);
  commit(&work, &format!("{name}.txt"), &format!("{name}\n"));
  git_ok(&work, &["push", "-q", "-u", "origin", name]);
  work
}

/// The landing context of a task clone, with its own session directory.
fn venue(worktree: &Path, branch: &str, session_id: &str) -> TaskLanding {
  let mut ctx = landing_ctx(worktree, branch);
  ctx.session_id = session_id.to_string();
  fs::create_dir_all(&ctx.session_dir).expect("the session directory is created");
  ctx
}

/// The waiting record `land` wrote before it registered the queued command. The first call of a non-web change records a
/// check with no inputs, which the queued push judges as a change that alters no page.
fn queue_record(pr: u64, sha: &str) -> LandingRecord {
  LandingRecord {
    final_step_taken: false,
    approved_sha: None,
    state: STATE_WAITING.to_string(),
    repo: "synthetic/synthetic".to_string(),
    base: "main".to_string(),
    sha: sha.to_string(),
    pr_url: Some(format!("https://example.test/owner/repo/pull/{pr}")),
    checks: Vec::new(),
    head_pushed_at: None,
    ci_passed_at: None,
    pushed_at: None,
    rebase_retries: 0,
    queue_ref: None,
    base_before: None,
    fix_rounds: 0,
    prior_write: None,
    new_failures: None,
    screenshot_check: Some(web_screenshots::ScreenshotCheck {
      body: None,
      evidence_dir: None,
      review_record: None,
      logging_only_confirmed: false,
    }),
    error: None,
  }
}

async fn git_async(repo: &Path, args: &[&str]) -> anyhow::Result<String> {
  let (ok, out, err) = git::git_stdout(repo, args, GIT_READ_TIMEOUT, "git").await;
  if !ok {
    anyhow::bail!("git {args:?} failed: {err}");
  }
  Ok(out.trim().to_string())
}

/// Pushes one empty commit onto origin's main from *work* and returns its sha: the outside write that a landing's
/// leased main push must notice.
async fn push_main_commit(work: &Path) -> anyhow::Result<String> {
  git_async(work, &["fetch", "-q", "origin", "main"]).await?;
  let tree = git_async(work, &["rev-parse", "origin/main^{tree}"]).await?;
  let message = format!("manual main move {}", MANUAL_MOVES.fetch_add(1, Ordering::Relaxed) + 1);
  let commit = git_async(
    work,
    &[
      "-c",
      "user.name=Synthetic",
      "-c",
      "user.email=synthetic@example.test",
      "commit-tree",
      &tree,
      "-p",
      "origin/main",
      "-m",
      &message,
    ],
  )
  .await?;
  git_async(work, &["push", "-q", "origin", &format!("{commit}:refs/heads/main")]).await?;
  Ok(commit)
}

/// The required checks of `gated_repo`, which the scripted remote holds green unless a test says otherwise.
const SYNTHETIC_CHECKS: [&str; 2] = ["rust-test", "Lint"];
/// The events a required check runs on in `gated_repo`'s `ci.yml`.
const SYNTHETIC_EVENTS: [&str; 2] = ["pull_request", "push"];
/// The start of every synthetic check run: long before any push, so no run waited for a runner inside a watch.
const SYNTHETIC_STARTED: &str = "2000-01-01T00:00:00Z";
/// A push time long before any test runs: a watch that starts from it has its whole bound elapsed at its first poll.
const LONG_AGO: &str = "2020-01-01T00:00:00Z";
/// The jobs URL of every synthetic workflow run; the fake answers the jobs read whatever URL it is given.
const SYNTHETIC_JOBS_URL: &str = "https://api.github.com/repos/synthetic/charlie-bot/actions/runs/1/jobs";

/// One check run of the scripted remote: `conclusion` is `None` while the run is still going.
fn synthetic_run(name: &str, event: &str, conclusion: Option<&str>) -> ObservedRun {
  ObservedRun {
    name: name.to_string(),
    conclusion: conclusion.map(str::to_string),
    url: Some(format!("https://runs.example.test/{name}/{event}")),
    completed_at: conclusion.map(|_| now_rfc3339()),
    event: Some(event.to_string()),
    run_conclusion: None,
    run_id: Some(1),
    jobs_url: Some(SYNTHETIC_JOBS_URL.to_string()),
    queued: false,
    started_at: Some(SYNTHETIC_STARTED.to_string()),
    rerun: false,
    id: 1,
  }
}

/// The runs of every required check on both landing events: green, except that a run in `set` with the same name and
/// event replaces the green one.
fn synthetic_runs(set: &[ObservedRun]) -> Vec<ObservedRun> {
  let mut runs = Vec::new();
  for name in SYNTHETIC_CHECKS {
    for event in SYNTHETIC_EVENTS {
      let run = set
        .iter()
        .find(|run| run.name == name && run.event.as_deref() == Some(event))
        .cloned()
        .unwrap_or_else(|| synthetic_run(name, event, Some("success")));
      runs.push(run);
    }
  }
  runs
}

/// The runs with their urls named by `sha`.
fn scoped(sha: &str, runs: Vec<ObservedRun>) -> Vec<ObservedRun> {
  runs
    .into_iter()
    .map(|mut run| {
      run.url = Some(scoped_url(sha, &run));
      run
    })
    .collect()
}

/// The url of `run` at `sha`.
fn scoped_url(sha: &str, run: &ObservedRun) -> String {
  format!("{}?sha={sha}", run.url.as_deref().unwrap_or_default())
}

/// A scripted GitHub for a queued landing. A sha's check runs come from its script: each read takes the next entry of
/// the script, and the last entry repeats. A sha with no script holds every required check green. A failing run names
/// its tests through `failing`, keyed by the run's url; a red run with no entry there has no JUnit report.
struct QueueRemote {
  scripts: Mutex<HashMap<String, VecDeque<Vec<ObservedRun>>>>,
  failing: Mutex<HashMap<String, Vec<TestId>>>,
  reads: Mutex<HashMap<String, usize>>,
  /// The tip of origin's main when each sha was first read, which tells whether the write came before the read.
  main_at_first_read: Mutex<HashMap<String, String>>,
  /// The worktree that each CI read ran in: the landing's own git, read from the task venue it was given.
  worktrees: Mutex<Vec<PathBuf>>,
  work: PathBuf,
  /// The title and body the scripted draft PR holds; a read of PR text with none set fails.
  pr_text: Option<(String, String)>,
  /// The message that every check-run read fails with once set: GitHub refuses the reads after the write.
  observe_error: Mutex<Option<(String, String)>>,
  /// Whether an unscripted commit's checks are still running, so its observation waits until a stop ends it.
  ci_pending: bool,
  /// The epoch second that the primary rate limit of each sha returns at: a check-run read of that sha before the reset
  /// answers rate-limited, and a read after it answers as scripted.
  rate_limits: Mutex<HashMap<String, i64>>,
  /// The scoped URL of each failing run whose report the rate limit refuses, with the epoch second the limit lifts.
  report_limits: Mutex<HashMap<String, i64>>,
  /// The `created_at` of each job of the scripted workflow runs, by job name.
  created: Mutex<HashMap<String, String>>,
  /// The check name of each job that the landing reran, in the order it reran them.
  reruns: Mutex<Vec<String>>,
}

/// The runs of a commit whose checks are all still running: every synthetic run with no conclusion.
fn pending_runs() -> Vec<ObservedRun> {
  let mut runs = Vec::new();
  for name in SYNTHETIC_CHECKS {
    for event in SYNTHETIC_EVENTS {
      runs.push(synthetic_run(name, event, None));
    }
  }
  runs
}

impl QueueRemote {
  fn new(work: &Path) -> QueueRemote {
    QueueRemote {
      scripts: Mutex::new(HashMap::new()),
      failing: Mutex::new(HashMap::new()),
      reads: Mutex::new(HashMap::new()),
      main_at_first_read: Mutex::new(HashMap::new()),
      worktrees: Mutex::new(Vec::new()),
      work: work.to_path_buf(),
      pr_text: None,
      observe_error: Mutex::new(None),
      ci_pending: false,
      rate_limits: Mutex::new(HashMap::new()),
      report_limits: Mutex::new(HashMap::new()),
      created: Mutex::new(HashMap::new()),
      reruns: Mutex::new(Vec::new()),
    }
  }

  /// Makes the check-run reads of `sha` answer rate-limited until the epoch second `reset`, as GitHub does while its
  /// primary quota is spent.
  fn rate_limit_until(&self, sha: &str, reset: i64) {
    self.rate_limits.lock().expect("the rate limit lock").insert(sha.to_string(), reset);
  }

  /// Makes the JUnit report of the failing `run` of `sha` refused by the rate limit until the epoch second `reset`.
  fn report_rate_limit_until(&self, sha: &str, run: &ObservedRun, reset: i64) {
    self.report_limits.lock().expect("the report limit lock").insert(scoped_url(sha, run), reset);
  }

  /// Makes the check-run reads of the commit that main gains after this call fail with `message`, as a GitHub refusal
  /// would at the observation of the write. Reads of the commit main holds now still succeed: the gate reads them.
  fn fail_observation(&self, message: &str) {
    let base = Command::new("git")
      .arg("-C")
      .arg(&self.work)
      .args(["ls-remote", "origin", "refs/heads/main"])
      .output()
      .expect("main reads");
    let base = String::from_utf8_lossy(&base.stdout).split_whitespace().next().unwrap_or_default().to_string();
    self.fail_observation_after(message, &base);
  }

  /// Makes the check-run reads of the commit after `base` fail once a write has moved main to that commit. A test that
  /// starts after a write passes its pre-write base explicitly, since main already holds the written commit.
  fn fail_observation_after(&self, message: &str, base: &str) {
    *self.observe_error.lock().expect("the observe lock") = Some((message.to_string(), base.to_string()));
  }

  /// Makes job `name` of the scripted workflow runs queued at `created_at`, an RFC 3339 time.
  fn job_created(&self, name: &str, created_at: &str) {
    self.created.lock().expect("the created lock").insert(name.to_string(), created_at.to_string());
  }

  /// Scripts the check-run reads of `sha`: each read takes the next run list, and the last one repeats. A run's url
  /// names its sha, so the same check of two commits keeps two failing-test entries.
  fn script(&self, sha: &str, reads: Vec<Vec<ObservedRun>>) {
    let reads: VecDeque<Vec<ObservedRun>> = reads.into_iter().map(|runs| scoped(sha, runs)).collect();
    self.scripts.lock().expect("the scripts lock").insert(sha.to_string(), reads);
  }

  /// Names the failing tests of `run`, a red run of `sha`.
  fn fails(&self, sha: &str, run: &ObservedRun, tests: &[&str]) {
    let tests = tests.iter().map(|name| TestId {
      binary: "synthetic::suite".to_string(),
      name: name.to_string(),
      detail: String::new(),
    });
    let url = scoped_url(sha, run);
    self.failing.lock().expect("the failing lock").insert(url, tests.collect());
  }

  /// The number of check-run reads of `sha` so far.
  fn reads_of(&self, sha: &str) -> usize {
    self.reads.lock().expect("the reads lock").get(sha).copied().unwrap_or(0)
  }

  /// The tip of origin's main at the first read of `sha`.
  fn main_at_first_read_of(&self, sha: &str) -> Option<String> {
    self.main_at_first_read.lock().expect("the main lock").get(sha).cloned()
  }
}

impl LandRemote for QueueRemote {
  async fn observed_runs(&self, ctx: &TaskLanding, sha: &str) -> anyhow::Result<RunsRead> {
    let refused = self.observe_error.lock().expect("the observe lock").clone();
    if let Some((message, base)) = refused {
      let tip = git_async(&self.work, &["ls-remote", "origin", "refs/heads/main"]).await?;
      let tip = tip.split_whitespace().next().unwrap_or_default();
      if tip == sha && sha != base {
        anyhow::bail!("{message}");
      }
    }
    self.worktrees.lock().expect("the worktrees lock").push(ctx.worktree.clone());
    if let Some(reset) = self.rate_limits.lock().expect("the rate limit lock").get(sha).copied()
      && epoch_now() < reset
    {
      return Ok(RunsRead::RateLimited { reset });
    }
    let count = {
      let mut reads = self.reads.lock().expect("the reads lock");
      let count = reads.entry(sha.to_string()).or_insert(0);
      *count += 1;
      *count
    };
    if count == 1 {
      let tip = git_async(&self.work, &["ls-remote", "origin", "refs/heads/main"]).await?;
      let tip = tip.split_whitespace().next().unwrap_or_default().to_string();
      self.main_at_first_read.lock().expect("the main lock").insert(sha.to_string(), tip);
    }
    let runs = {
      let mut scripts = self.scripts.lock().expect("the scripts lock");
      match scripts.get_mut(sha) {
        Some(reads) if reads.len() > 1 => reads.pop_front().expect("the script holds a read"),
        Some(reads) => reads.front().cloned().expect("the script holds a read"),
        None if self.ci_pending => pending_runs(),
        None => synthetic_runs(&[]),
      }
    };
    // The read keeps the newest pull_request run of each check, as `join_runs` does for GitHub's list.
    Ok(RunsRead::Runs(newest_pull_request_runs(runs)))
  }

  async fn run_jobs(&self, _ctx: &TaskLanding, _jobs_url: &str) -> anyhow::Result<PagedRead> {
    let created = self.created.lock().expect("the created lock");
    let jobs = created.iter().map(|(name, at)| serde_json::json!({ "name": name, "created_at": at })).collect();
    Ok(PagedRead::Items(jobs))
  }

  async fn failing_tests(&self, _ctx: &TaskLanding, run: &ObservedRun) -> anyhow::Result<Option<JobFailures>> {
    let url = run.url.as_deref().unwrap_or_default();
    if let Some(reset) = self.report_limits.lock().expect("the report limit lock").get(url).copied()
      && epoch_now() < reset
    {
      return Err(RateLimited::new(format!("the report of {url}"), reset)?.into());
    }
    Ok(self.failing.lock().expect("the failing lock").get(url).cloned().map(JobFailures::Tests))
  }

  async fn failed_steps(&self, _ctx: &TaskLanding, _run: &ObservedRun) -> anyhow::Result<Vec<String>> {
    Ok(Vec::new())
  }

  async fn close_task_prs(&self, _ctx: &TaskLanding, _published: &str, _sha: &str) -> anyhow::Result<()> {
    Ok(())
  }

  async fn ready_pr(&self, _ctx: &TaskLanding, _pr_url: &str) -> anyhow::Result<()> {
    Ok(())
  }

  async fn rerun_job(&self, _ctx: &TaskLanding, run: &ObservedRun) -> anyhow::Result<()> {
    self.reruns.lock().expect("the reruns lock").push(run.name.clone());
    Ok(())
  }

  async fn pr_text(&self, _ctx: &TaskLanding, _pr_url: &str) -> anyhow::Result<ResolvedPrText> {
    let (title, body) = self.pr_text.clone().ok_or_else(|| anyhow::anyhow!("the scripted PR holds no text"))?;
    Ok(ResolvedPrText { title, body })
  }
}

/// An owner whose wake program is a stub: it refuses a `--cmd` wake that names no session cgroup, as the CLI does, and
/// records the cgroup of each wake it starts. For a trigger registration it writes the pending trigger file that the
/// queue's dedupe reads; a cancel removes that file.
fn stub_owner(root: &Path, worktree: &Path, session_id: &str) -> (land_queue::Owner, PathBuf) {
  let session_dir = root.join("sessions").join(session_id);
  let triggers = layout::triggers_dir(&session_dir);
  fs::create_dir_all(&triggers).expect("the triggers directory is created");
  let log = root.join(format!("{session_id}-program.log"));
  let placed = root.join(format!("{session_id}-cgroup.log"));
  fs::write(&placed, "").expect("the placed cgroup log is created");
  let program = root.join(format!("{session_id}-program.sh"));
  let script = format!(
    r#"#!/bin/sh
case " $* " in
  *" --cmd "*)
    if [ -z "$CHARLIEBOT_SESSION_CGROUP" ]; then
      echo "CHARLIEBOT_SESSION_CGROUP is unset: a --cmd watch runs in the session cgroup, and nothing was started" >&2
      exit 1
    fi
    if [ ! -d "$CHARLIEBOT_SESSION_CGROUP" ]; then
      echo "the session cgroup $CHARLIEBOT_SESSION_CGROUP does not exist" >&2
      exit 1
    fi
    printf '%s\n' "$CHARLIEBOT_SESSION_CGROUP" >> "{placed}"
    ;;
esac
printf '%s\n' "$*" >> "{log}"
case " $* " in
  *" trigger cancel "*)
    id=
    for argument in "$@"; do id=$argument; done
    rm -f "{triggers}/"*"$id"*
    ;;
  *" session trigger "*)
    message=
    previous=
    for argument in "$@"; do
      if [ "$previous" = "--message" ]; then message=$argument; fi
      previous=$argument
    done
    printf '{{"id":"wake-%s","message":"%s","status":"pending"}}\n' "$$" "$message" > "{triggers}/wake-$$.json"
    ;;
esac
exit 0
"#,
    log = log.display(),
    placed = placed.display(),
    triggers = triggers.display()
  );
  write_executable(&program, script);
  let owner = land_queue::Owner {
    session_id: session_id.to_string(),
    session_dir,
    worktree: worktree.to_path_buf(),
    program,
    session_cgroup: test_config(root),
  };
  (owner, log)
}

/// The session cgroups where the stub of `session_id` started each `--cmd` wake, in registration order.
fn placed_cgroups(root: &Path, session_id: &str) -> Vec<PathBuf> {
  let placed = root.join(format!("{session_id}-cgroup.log"));
  fs::read_to_string(&placed).expect("the placed cgroup log reads").lines().map(PathBuf::from).collect()
}

fn landed_record(end: anyhow::Result<QueueEnd>, who: &str) -> LandingRecord {
  match end.expect("the landing ends without an error") {
    QueueEnd::Record(record) => *record,
    QueueEnd::Superseded => panic!("{who} was superseded"),
  }
}

struct ReadyDraftState;

impl land_queue::merge::DraftState for ReadyDraftState {
  async fn is_draft(&self, _worktree: &Path, _repo: &str, _pr: u64) -> anyhow::Result<bool> {
    Ok(false)
  }
}

/// Drives a waiting landing until origin shows its entry for `pr` under `owner`, and returns that entry's heartbeat.
/// The run itself stays unfinished.
async fn wait_for_entry<T, F>(site: &land_queue::Site, owner: &str, pr: u64, run: &mut Pin<Box<F>>) -> land_queue::Beat
where
  F: Future<Output = anyhow::Result<T>>,
{
  tokio::time::timeout(Duration::from_secs(30), async {
    loop {
      let view = site.read().await.expect("the queue reads");
      if let Some((_, beat)) = view.entry_of(pr, owner) {
        return beat.clone();
      }
      tokio::select! {
        result = run.as_mut() => panic!(
          "the landing ended before it queued: {:?}",
          result.err().map(|error| format!("{error:#}"))
        ),
        _ = tokio::time::sleep(Duration::from_millis(5)) => {}
      }
    }
  })
  .await
  .expect("the landing queued within 30 s")
}

/// Makes origin decline each push that moves the ref that `flag` names, for as long as `flag` exists. A deletion of
/// the ref passes, and each declined push is logged in the returned file. A budget written by `arm_decline_budget`
/// limits the declines to its count. The wrapper runs in front of the leak scanner that
/// `install_pre_receive_leak_scan` installed, which still checks every other push.
fn decline_moves_of_the_flagged_ref(origin: &Path, flag: &Path) -> PathBuf {
  let scanner = origin.join("hooks/pre-receive.scan");
  fs::rename(origin.join("hooks/pre-receive"), &scanner).expect("the leak scanner hook is moved aside");
  let log = flag.with_file_name("declined.log");
  let budget = flag.with_file_name("decline-budget");
  let script = format!(
    r#"#!/bin/sh
input=$(cat)
flag='{flag}'
log='{log}'
budget='{budget}'
decline=0
if [ -f "$flag" ]; then
  target=$(cat "$flag")
  case "$input" in
    *" $target"*)
      case "$input" in
        *" 0000000000000000000000000000000000000000 $target"*) ;;
        *) decline=1 ;;
      esac
      ;;
  esac
fi
if [ "$decline" = 1 ] && [ -f "$budget" ]; then
  left=$(cat "$budget")
  if [ "$left" -gt 0 ]; then
    echo $((left - 1)) > "$budget"
  else
    decline=0
  fi
fi
if [ "$decline" = 1 ]; then
  echo "declined by the test: $target" >> "$log"
  echo "declined by the test: $target" >&2
  exit 1
fi
printf '%s\n' "$input" | '{scanner}'
"#,
    flag = flag.display(),
    log = log.display(),
    budget = budget.display(),
    scanner = scanner.display()
  );
  let hook = origin.join("hooks/pre-receive");
  write_executable(&hook, script);
  log
}

/// A task session under `home` whose metadata names `repo` as its repository, and whose one run record names `work`
/// as the worktree on `branch`. `TaskLanding::load` reads that record as the task's landing venue.
fn write_task_session(home: &Path, session_id: &str, repo: &Path, work: &Path, branch: &str) {
  git_ok(repo, &["fetch", "-q", "origin", "main"]);
  git_ok(repo, &["fetch", "-q", "origin", branch]);
  let local_branch = format!("refs/heads/{branch}");
  let exists = Command::new("git")
    .arg("-C")
    .arg(repo)
    .args(["show-ref", "--verify", "--quiet", &local_branch])
    .status()
    .expect("git checks the task branch")
    .success();
  if !exists {
    git_ok(repo, &["branch", branch, "refs/remotes/origin/main"]);
    git_ok(repo, &["update-ref", &local_branch, &format!("refs/remotes/origin/{branch}")]);
  }
  write_session_records(home, session_id, repo, work, branch, "main", "main");
}

/// A task session whose spec names `task_base` and whose one run record names `work` as the worktree on `branch`, with
/// `run_base` as the record's base. `TaskLanding::load` reads that record as the task's landing venue.
fn write_session_records(
  home: &Path,
  session_id: &str,
  repo: &Path,
  work: &Path,
  branch: &str,
  task_base: &str,
  run_base: &str,
) {
  let session_dir = home.join("sessions").join(session_id);
  fs::create_dir_all(&session_dir).expect("the session directory is created");
  let metadata = json!({
    "name": "task",
    "schema_version": 2,
    "profile": "worker",
    "task": { "repo_path": repo.display().to_string(), "base_branch": task_base },
  });
  fs::write(layout::metadata_path(&session_dir), metadata.to_string()).expect("the session metadata is written");
  let mut run = test_fixtures::run_record(session_id, "run-landing", RunKind::Work);
  run.repo_path = Some(repo.display().to_string());
  run.base_branch = Some(run_base.to_string());
  run.branch_name = Some(branch.to_string());
  run.worktree_path = Some(work.display().to_string());
  let run_dir = layout::runs_dir(&session_dir).join(&run.id);
  fs::create_dir_all(&run_dir).expect("the run directory is created");
  fs::write(run_dir.join(run_records::RUN_METADATA_NAME), run_records::run_record_text(&run))
    .expect("the run record is written");
}

/// The subjects of origin's main, oldest first, as the test clones see them.
async fn main_subjects(repo: &Path) -> Vec<String> {
  assert!(git::git_stdout(repo, &["fetch", "-q", "origin", "main"], GIT_WRITE_TIMEOUT, "git fetch").await.0);
  read_main_subjects(repo).await
}

/// The subjects of the `origin/main` that the clone last fetched, oldest first.
async fn read_main_subjects(repo: &Path) -> Vec<String> {
  git_async(repo, &["log", "--reverse", "--format=%s", "origin/main"])
    .await
    .expect("the log reads")
    .lines()
    .map(str::to_string)
    .collect()
}

/// The merge command of a queued pull request merge: a squash-like empty commit on main.
fn merge_command(work: &Path, pr: u64) -> String {
  let dir = work.display();
  format!(
    "git -C {dir} fetch -q origin main && git -C {dir} checkout -q -B landqueue origin/main && \
       git -C {dir} -c user.name=Synthetic -c user.email=synthetic@example.test commit -q --allow-empty -m 'merged PR {pr}' && \
       git -C {dir} push -q origin landqueue:main"
  )
}

const CADENCE: Cadence =
  Cadence { poll: Duration::from_millis(5), check_poll: Duration::from_millis(5), beat: Duration::from_millis(30) };
const SESSION_A: &str = "00000000-0000-4000-8000-000000000001";
const SESSION_B: &str = "00000000-0000-4000-8000-000000000002";
const SESSION_C: &str = "00000000-0000-4000-8000-000000000003";
const SESSION_MERGE: &str = "00000000-0000-4000-8000-000000000004";
const SESSION_E: &str = "00000000-0000-4000-8000-000000000005";
const SESSION_F: &str = "00000000-0000-4000-8000-000000000006";
const SESSION_DIRECT: &str = "00000000-0000-4000-8000-000000000007";
const SESSION_QUEUED: &str = "00000000-0000-4000-8000-000000000008";
const SESSION_H: &str = "00000000-0000-4000-8000-000000000009";
const SESSION_REPLACEMENT: &str = "00000000-0000-4000-8000-000000000010";
const SESSION_REFUSED: &str = "00000000-0000-4000-8000-000000000011";
const SESSION_REPEAT: &str = "00000000-0000-4000-8000-000000000012";
const SESSION_EDIT: &str = "00000000-0000-4000-8000-000000000013";
const SESSION_NEW_COMMIT: &str = "00000000-0000-4000-8000-000000000014";
const SESSION_CI_FAILED: &str = "00000000-0000-4000-8000-000000000015";
const SESSION_SIGNAL: &str = "00000000-0000-4000-8000-000000000016";
const SESSION_LANDED_REPEAT: &str = "00000000-0000-4000-8000-000000000017";
const SESSION_WORKTREE_GONE: &str = "00000000-0000-4000-8000-000000000018";
const SESSION_NO_LIST: &str = "00000000-0000-4000-8000-000000000019";
const SESSION_BAD_WORKFLOW: &str = "00000000-0000-4000-8000-000000000020";
const SESSION_OBSERVE_FAILS: &str = "00000000-0000-4000-8000-000000000021";
const SESSION_STOPPED_AFTER_WRITE: &str = "00000000-0000-4000-8000-000000000022";
const SESSION_STOPPED_BEFORE_WRITE: &str = "00000000-0000-4000-8000-000000000023";
const SESSION_ERROR_EXIT: &str = "00000000-0000-4000-8000-000000000024";
const SESSION_STALE_AHEAD: &str = "00000000-0000-4000-8000-000000000025";
const SESSION_FIX_ROUNDS: &str = "00000000-0000-4000-8000-000000000026";
const SESSION_OBSERVE_MOVED: &str = "00000000-0000-4000-8000-000000000027";
const SESSION_DRIFTED_REPEAT: &str = "00000000-0000-4000-8000-000000000028";
/// The environment that hands `queued_landing_child` its paths: the profile home, the queued sha, the remote's work
/// clone, and the file the child writes its outcome to. A set `CHILD_ORIGIN_GITHUB_ENV` makes the child's origin
/// GitHub, because the synthetic origin is a file URL.
const CHILD_HOME_ENV: &str = "CHARLIEBOT_LAND_TEST_CHILD_HOME";
const CHILD_SHA_ENV: &str = "CHARLIEBOT_LAND_TEST_CHILD_SHA";
const CHILD_REMOTE_ENV: &str = "CHARLIEBOT_LAND_TEST_CHILD_REMOTE";
const CHILD_RESULT_ENV: &str = "CHARLIEBOT_LAND_TEST_CHILD_RESULT";
const CHILD_ORIGIN_GITHUB_ENV: &str = "CHARLIEBOT_LAND_TEST_CHILD_ORIGIN_GITHUB";
/// A set `CHILD_CI_PENDING_ENV` makes the commit that the child writes report checks that are still running. The head
/// and main's tip conclude green, as a head must before it is queued.
const CHILD_CI_PENDING_ENV: &str = "CHARLIEBOT_LAND_TEST_CHILD_CI_PENDING";
/// The GitHub API base that a GitHub child's status write posts to: the parent's stand-in, which counts the writes.
const CHILD_STATUS_API_ENV: &str = "CHARLIEBOT_LAND_TEST_CHILD_STATUS_API";

#[tokio::test]
#[ignore = "integration"]
async fn landings_and_a_merge_reach_main_in_enqueue_order() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  gated_repo(root.path(), "main");
  let a_work = task_clone(root.path(), "task-a");
  let b_work = task_clone(root.path(), "task-b");
  let c_work = task_clone(root.path(), "task-c");
  let merge_work = task_clone(root.path(), "merge-work");
  let remote_work = task_clone(root.path(), "remote-work");
  let home = root.path().join("home");
  fs::create_dir_all(&home).expect("the home is created");
  let a = venue(&a_work, "task-a", SESSION_A);
  let b = venue(&b_work, "task-b", SESSION_B);
  let c = venue(&c_work, "task-c", SESSION_C);
  let (sha_a, sha_b, sha_c) = (head(&a_work), head(&b_work), head(&c_work));
  for (ctx, pr, sha) in [(&a, 101, &sha_a), (&b, 102, &sha_b), (&c, 103, &sha_c)] {
    write_landing_record(&ctx.session_dir, &queue_record(pr, sha)).expect("the landing record is written");
  }
  let remote = QueueRemote::new(&remote_work);
  let registry = RuntimeHooks::new();
  // A holder keeps the turn while the four entries queue, so the order of the queue is the order they entered it.
  let site = land_queue::Site::new(a_work.clone());
  let main_tip = git_async(&a_work, &["rev-parse", "origin/main"]).await.expect("the main tip reads");
  let mut holder = land_queue::Claim::direct(&site, 900, &main_tip);
  assert_eq!(holder.take_turn().await.expect("the holder takes the turn"), land_queue::Take::Taken);
  let (owner_a, owner_b, owner_c) = (
    land_queue::owner_token(SESSION_A).expect("the session id names a token"),
    land_queue::owner_token(SESSION_B).expect("the session id names a token"),
    land_queue::owner_token(SESSION_C).expect("the session id names a token"),
  );

  let mut a_run = Box::pin(queued_landing(&a, &registry, &home, &sha_a, &remote, CADENCE));
  wait_for_entry(&site, &owner_a, 101, &mut a_run).await;
  // The merge enters between A and B: its order key is the time it queues.
  let merge_site = land_queue::Site::new(merge_work.clone());
  let (owner, _log) = stub_owner(root.path(), &merge_work, SESSION_MERGE);
  let merge_head = head(&merge_work);
  let merge_cmd = merge_command(&merge_work, 104);
  tokio::time::sleep(Duration::from_millis(20)).await;
  let merge_key =
    u64::try_from(OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000).expect("the clock is after 1970");
  let gate = tokio::time::timeout(
    Duration::from_secs(10),
    land_queue::merge::pr_merge_gate(
      &merge_site,
      Some(&owner),
      104,
      "synthetic/synthetic",
      false,
      &merge_head,
      Some(&merge_cmd),
      None,
      CADENCE,
      land_queue::QueueOrder::Timed(merge_key),
    ),
  )
  .await
  .expect("the merge gate answers")
  .expect("the merge gate reads the queue");
  assert_eq!(gate, land_queue::merge::MergeGate::Queued, "the held turn queues the merge");
  let merge_run = Box::pin(land_queue::merge::run_pr_merge_queued(
    &merge_site,
    &owner,
    "synthetic/synthetic",
    104,
    &merge_cmd,
    ReadyDraftState,
    CADENCE,
    Duration::from_secs(30),
  ));

  tokio::time::sleep(Duration::from_millis(20)).await;
  let mut b_run = Box::pin(queued_landing(&b, &registry, &home, &sha_b, &remote, CADENCE));
  wait_for_entry(&site, &owner_b, 102, &mut b_run).await;
  tokio::time::sleep(Duration::from_millis(20)).await;
  let mut c_run = Box::pin(queued_landing(&c, &registry, &home, &sha_c, &remote, CADENCE));
  wait_for_entry(&site, &owner_c, 103, &mut c_run).await;

  let (released, a_end, b_end, c_end, merge_end) = tokio::join!(holder.release(), a_run, b_run, c_run, merge_run);
  released.expect("the holder releases the turn");
  assert_eq!(merge_end.expect("the queued merge ends without an error"), 0);
  let (a_record, b_record, c_record) =
    (landed_record(a_end, "A"), landed_record(b_end, "B"), landed_record(c_end, "C"));
  for record in [&a_record, &b_record, &c_record] {
    assert_eq!(record.state, STATE_LANDED);
    assert!(record.pushed_at.is_some(), "{} names its write", record.sha);
  }
  // The merge key sits between A's and B's entries, so main takes exactly the queue's order.
  assert_eq!(
    main_subjects(&a_work).await,
    vec![
      "base".to_string(),
      "workflow".to_string(),
      "task-a.txt".to_string(),
      "merged PR 104".to_string(),
      "task-b.txt".to_string(),
      "task-c.txt".to_string()
    ]
  );
  let view = site.read().await.expect("the queue reads");
  assert!(view.turn.is_none() && view.entries.is_empty(), "the queue is empty after the landings");
}

/// The write comes before the post-write CI read, and the next landing does not wait for the CI of the one before it:
/// B writes main while A's CI still runs. B's own record then waits for A's CI, its parent, which settles once the test lets it.
#[tokio::test]
#[ignore = "integration"]
async fn a_landing_writes_main_while_the_landing_before_it_still_waits_for_its_ci() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  gated_repo(root.path(), "main");
  let a_work = task_clone(root.path(), "task-a");
  let b_work = task_clone(root.path(), "task-b");
  let remote_work = task_clone(root.path(), "remote-work");
  let home = root.path().join("home");
  fs::create_dir_all(&home).expect("the home is created");
  let a = venue(&a_work, "task-a", SESSION_A);
  let b = venue(&b_work, "task-b", SESSION_B);
  let (sha_a, sha_b) = (head(&a_work), head(&b_work));
  write_landing_record(&a.session_dir, &queue_record(201, &sha_a)).expect("the landing record is written");
  write_landing_record(&b.session_dir, &queue_record(202, &sha_b)).expect("the landing record is written");
  let remote = QueueRemote::new(&remote_work);
  // A's push run is still going until the test settles it.
  remote.script(&sha_a, vec![synthetic_runs(&[synthetic_run("rust-test", "push", None)])]);
  let registry = RuntimeHooks::new();
  let a_run = queued_landing(&a, &registry, &home, &sha_a, &remote, CADENCE);
  let b_run = async {
    // B enters the queue after A, so A holds the earlier place.
    tokio::time::sleep(Duration::from_millis(200)).await;
    queued_landing(&b, &registry, &home, &sha_b, &remote, CADENCE).await
  };
  let watch = async {
    wait_until_on_main(&a_work, "task-b.txt").await;
    remote.script(&sha_a, vec![synthetic_runs(&[])]);
  };
  let (a_end, b_end, ()) = tokio::time::timeout(Duration::from_secs(60), async { tokio::join!(a_run, b_run, watch) })
    .await
    .expect("B writes while A's CI still runs, and both settle");
  assert_ne!(
    remote.main_at_first_read_of(&sha_a).as_deref(),
    Some(sha_a.as_str()),
    "A reads its checks before its own write"
  );
  assert_eq!(landed_record(a_end, "A").state, STATE_LANDED);
  assert_eq!(landed_record(b_end, "B").state, STATE_LANDED);
  assert!(remote.reads_of(&sha_a) > 1, "A's CI was read again before it settled");
}

/// A head whose pull-request check is still running waits outside the queue: it holds no entry and no turn while it
/// waits, so the landing after it takes the turn and writes main, and the head enters the queue and writes once its
/// check concludes.
#[tokio::test]
#[ignore = "integration"]
async fn a_queued_head_with_a_running_pull_request_check_waits_outside_the_queue_while_another_landing_writes() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  gated_repo(root.path(), "main");
  let a_work = task_clone(root.path(), "task-a");
  let b_work = task_clone(root.path(), "task-b");
  let remote_work = task_clone(root.path(), "remote-work");
  let holder_work = task_clone(root.path(), "holder");
  let home = root.path().join("home");
  fs::create_dir_all(&home).expect("the home is created");
  let a = venue(&a_work, "task-a", SESSION_A);
  let b = venue(&b_work, "task-b", SESSION_B);
  let (sha_a, sha_b) = (head(&a_work), head(&b_work));
  write_landing_record(&a.session_dir, &queue_record(201, &sha_a)).expect("the landing record is written");
  write_landing_record(&b.session_dir, &queue_record(202, &sha_b)).expect("the landing record is written");
  let remote = QueueRemote::new(&remote_work);
  // A's pull-request check is still running until the test concludes it, after B has written main.
  remote.script(&sha_a, vec![synthetic_runs(&[synthetic_run("rust-test", "pull_request", None)])]);
  let registry = RuntimeHooks::new();
  let holder_site = land_queue::Site::new(holder_work.clone());
  let a_key = land_queue::owner_token(SESSION_A).expect("A's session id names a token");
  let a_run = queued_landing(&a, &registry, &home, &sha_a, &remote, CADENCE);
  let b_run = async {
    tokio::time::sleep(Duration::from_millis(200)).await;
    queued_landing(&b, &registry, &home, &sha_b, &remote, CADENCE).await
  };
  let watch = async {
    wait_until_on_main(&a_work, "task-b.txt").await;
    // A waits for its check outside the queue, so it holds no entry while B writes main.
    let view = a.queue_site().read().await.expect("the queue reads");
    assert!(view.entries.iter().all(|(name, _)| name.pr != 201), "A holds no queue entry while its check runs");
    git_async(&holder_work, &["fetch", "origin", "main"]).await.expect("the holder fetches main");
    let main_tip = git_async(&holder_work, &["rev-parse", "origin/main"]).await.expect("the holder reads main");
    let mut holder = land_queue::Claim::direct(&holder_site, 900, &main_tip);
    assert_eq!(holder.take_turn().await.expect("the holder takes the turn"), land_queue::Take::Taken);
    let ready_after_ms =
      u64::try_from(OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000).expect("the clock is after 1970");
    remote.script(&sha_a, vec![synthetic_runs(&[])]);
    let order_ms = tokio::time::timeout(Duration::from_secs(10), async {
      loop {
        let view = a.queue_site().read().await.expect("A's queue entry reads");
        if let Some((name, _)) = view.entry_of(201, &a_key) {
          return name.order_ms;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
      }
    })
    .await
    .expect("A enters after its check concludes");
    assert!(order_ms >= ready_after_ms, "A's queue order starts after its checks clear");
    holder.release().await.expect("the holder releases the turn");
  };
  let (a_end, b_end, ()) = tokio::time::timeout(Duration::from_secs(60), async { tokio::join!(a_run, b_run, watch) })
    .await
    .expect("B writes while A waits for its check, and A writes after the check concludes");
  assert_ne!(
    remote.main_at_first_read_of(&sha_a).as_deref(),
    Some(sha_a.as_str()),
    "A reads its checks before its own write"
  );
  assert_eq!(landed_record(a_end, "A").state, STATE_LANDED);
  assert_eq!(landed_record(b_end, "B").state, STATE_LANDED);
  assert!(remote.reads_of(&sha_a) > 1, "A's check is read until it concludes");
}

/// Waits until origin's main holds a commit with the file `file`, polling it every 50 ms. A poll whose fetch fails is
/// asked again: the landings under test push to origin while the poll fetches it, and a fetch can lose a ref to a push.
/// The last fetch error is part of the panic when `file` never arrives.
async fn wait_until_on_main(repo: &Path, file: &str) {
  let mut last_error = String::new();
  let arrived = tokio::time::timeout(Duration::from_secs(30), async {
    loop {
      let (fetched, _, error) =
        git::git_stdout(repo, &["fetch", "-q", "origin", "main"], GIT_WRITE_TIMEOUT, "git fetch").await;
      if fetched && read_main_subjects(repo).await.iter().any(|subject| subject == file) {
        return;
      }
      last_error = error;
      tokio::time::sleep(Duration::from_millis(50)).await;
    }
  })
  .await;
  assert!(arrived.is_ok(), "main never held {file}; the last fetch said: {last_error}");
}

#[tokio::test]
#[ignore = "integration"]
async fn a_repeat_landing_call_registers_nothing_and_a_new_head_replaces_the_entry() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  gated_repo(root.path(), "main");
  let work = task_clone(root.path(), "task");
  let remote_work = task_clone(root.path(), "remote-work");
  let holder_work = task_clone(root.path(), "holder");
  let home = root.path().join("home");
  fs::create_dir_all(&home).expect("the home is created");
  let ctx = venue(&work, "task", SESSION_C);
  let sha = head(&work);
  write_landing_record(&ctx.session_dir, &queue_record(301, &sha)).expect("the landing record is written");
  let site = land_queue::Site::new(work.clone());
  let (owner, log) = stub_owner(root.path(), &work, SESSION_C);
  let owner_key = land_queue::owner_token(SESSION_C).expect("the session id names a token");
  let remote = QueueRemote::new(&remote_work);
  assert_eq!(
    land_queue::arm_landing(&site, &owner, 301, &sha).await.expect("the first call registers"),
    land_queue::Armed::Registered
  );
  // A holder keeps the turn, so the queued command waits behind it.
  let holder_site = land_queue::Site::new(holder_work.clone());
  let main_tip = git_async(&holder_work, &["rev-parse", "origin/main"]).await.expect("the main tip reads");
  let mut holder = land_queue::Claim::direct(&holder_site, 600, &main_tip);
  assert_eq!(holder.take_turn().await.expect("the holder takes the turn"), land_queue::Take::Taken);
  let registry = RuntimeHooks::new();
  let mut run = Box::pin(queued_landing(&ctx, &registry, &home, &sha, &remote, CADENCE));
  wait_for_entry(&site, &owner_key, 301, &mut run).await;
  // A repeat call for the same head registers no second command.
  assert_eq!(
    land_queue::arm_landing(&site, &owner, 301, &sha).await.expect("the repeat reads"),
    land_queue::Armed::Existing
  );
  let registered = fs::read_to_string(&log).expect("the program log reads");
  assert_eq!(registered.matches("session trigger").count(), 1, "no second trigger was registered: {registered}");
  // A new head replaces the old entry and registers the new head's command. `land` writes the new head's record
  // before it arms the command, and the old command reads that record to see that it was superseded.
  commit(&work, "two.txt", "two\n");
  let new_sha = head(&work);
  write_landing_record(&ctx.session_dir, &queue_record(301, &new_sha)).expect("the new landing record is written");
  assert_eq!(
    land_queue::arm_landing(&site, &owner, 301, &new_sha).await.expect("the new head registers"),
    land_queue::Armed::Registered
  );
  let view = site.read().await.expect("the queue reads");
  assert!(view.entry_of(301, &owner_key).is_none(), "the replaced head's entry was removed");
  assert!(matches!(run.await.expect("the old command ends"), QueueEnd::Superseded), "the moved head supersedes it");
  holder.release().await.expect("the holder releases the turn");
}

#[tokio::test]
#[ignore = "integration"]
async fn a_repeat_land_call_keeps_a_queued_landing_while_main_moves_behind_a_holder() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let repo = synthetic_queue_repo(root.path(), "main");
  // `TaskLanding::load` reads the repository's owner and name from its origin URL, which a file URL carries.
  let origin_url = format!("file://{}", root.path().join("origin.git").display());
  git_ok(&repo, &["remote", "set-url", "origin", &origin_url]);
  let work = task_clone(root.path(), "task");
  // The repository a worktree is cut from holds the task's commits, so the queued landing reads the head from it.
  git_ok(&repo, &["fetch", "-q", "origin", "task"]);
  let holder_work = task_clone(root.path(), "holder");
  let outside = task_clone(root.path(), "outside");
  // The profile home is the root: its `sessions` directory holds the task session and the stub owner's session.
  let home = root.path();
  write_task_session(home, SESSION_REPEAT, &repo, &work, "task");
  let mut ctx = TaskLanding::load(home, SESSION_REPEAT, &test_config(home)).await.expect("the task session loads");
  let sha = head(&work);
  write_landing_record(&ctx.session_dir, &queue_record(601, &sha)).expect("the landing record is written");
  let site = land_queue::Site::new(work.clone());
  let (owner, program_log) = stub_owner(root.path(), &work, SESSION_REPEAT);
  // The wake of each queued command runs the stub program, which records its calls.
  ctx.queue_program = owner.program.clone();
  let owner_key = land_queue::owner_token(SESSION_REPEAT).expect("the session id names a token");
  assert_eq!(
    land_queue::arm_landing(&site, &owner, 601, &sha).await.expect("the first call registers"),
    land_queue::Armed::Registered
  );
  // A holder takes the turn, so the queued command waits behind it.
  let holder_site = land_queue::Site::new(holder_work.clone());
  let main_tip = git_async(&holder_work, &["rev-parse", "origin/main"]).await.expect("the main tip reads");
  let mut holder = land_queue::Claim::direct(&holder_site, 600, &main_tip);
  assert_eq!(holder.take_turn().await.expect("the holder takes the turn"), land_queue::Take::Taken);
  let registry = RuntimeHooks::new();
  let remote = QueueRemote::new(&outside);
  let mut run = Box::pin(queued_landing(&ctx, &registry, home, &sha, &remote, CADENCE));
  let entry = wait_for_entry(&site, &owner_key, 601, &mut run).await;
  // Another landing moves main while the queued command waits.
  let moved = push_main_commit(&outside).await.expect("the other landing moves main");
  git_async(&holder_work, &["fetch", "-q", "origin", "main"]).await.expect("the main fetch runs");
  assert_eq!(git_async(&holder_work, &["rev-parse", "origin/main"]).await.expect("the main tip reads"), moved);

  // A repeat call returns the waiting record and leaves the entry, its key and the task branch head as they were.
  let repeated =
    land_in(&ctx, &registry, home, &LandOptions::default(), &remote).await.expect("the repeat call returns");
  assert_eq!((repeated.state.as_str(), repeated.sha.as_str()), (STATE_WAITING, sha.as_str()));
  // A repo review run without a review start repeats the call: its refusal is checked after the waiting record returns.
  let review = review_run_without_start(SESSION_REPEAT, &repo);
  let by_review = LandOptions {
    review: crate::landing_caller::ReviewGuard::of_run(home, Some(&review)).expect("the review guard reads"),
    ..LandOptions::default()
  };
  let repeated_by_review =
    land_in(&ctx, &registry, home, &by_review, &remote).await.expect("the review run's repeat call returns");
  assert_eq!((repeated_by_review.state.as_str(), repeated_by_review.sha.as_str()), (STATE_WAITING, sha.as_str()));
  assert_eq!(head(&work), sha, "the task branch keeps its head");
  let view = site.read().await.expect("the queue reads");
  let (name, beat) = view.entry_of(601, &owner_key).expect("the entry still waits");
  assert_eq!(name.refname(), entry.refname, "the entry keeps its key");
  assert_eq!(beat.parent, sha, "the entry still names the landed head");
  let registered = fs::read_to_string(&program_log).expect("the program log reads");
  assert_eq!(registered.matches("session trigger").count(), 1, "no second command was registered: {registered}");

  // Once the holder releases the turn, the queued command takes it and lands the head on the moved main.
  let (released, end) = tokio::join!(holder.release(), run);
  released.expect("the holder releases the turn");
  assert_eq!(landed_record(end, "the queued landing").state, STATE_LANDED_NO_CI);
}

/// A PR can merge while its landing waits. The queued command records that merged commit, even when main has since moved.
#[tokio::test]
#[ignore = "integration"]
async fn a_queued_task_merged_while_waiting_records_its_commit_not_the_later_main_tip() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let repo = synthetic_queue_repo(root.path(), "main");
  let origin_url = format!("file://{}", root.path().join("origin.git").display());
  git_ok(&repo, &["remote", "set-url", "origin", &origin_url]);
  let work = task_clone(root.path(), "task");
  git_ok(&work, &["remote", "set-url", "origin", &origin_url]);
  let holder_work = task_clone(root.path(), "holder");
  let outside = task_clone(root.path(), "outside");
  let home = root.path();
  write_task_session(home, SESSION_REPEAT, &work, &work, "task");
  let mut ctx = TaskLanding::load(home, SESSION_REPEAT, &test_config(home)).await.expect("the task session loads");
  let landed_sha = head(&work);
  let base_before =
    git_async(&work, &["rev-parse", &format!("{landed_sha}^1")]).await.expect("the task commit's parent reads");
  write_landing_record(&ctx.session_dir, &queue_record(601, &landed_sha)).expect("the landing record is written");
  let (owner, _) = stub_owner(root.path(), &work, SESSION_REPEAT);
  ctx.queue_program = owner.program.clone();
  let owner_key = land_queue::owner_token(SESSION_REPEAT).expect("the session id names a token");
  let site = land_queue::Site::new(work.clone());
  let main_tip = git_async(&holder_work, &["rev-parse", "origin/main"]).await.expect("the main tip reads");
  let mut holder = land_queue::Claim::direct(&land_queue::Site::new(holder_work.clone()), 600, &main_tip);
  assert_eq!(holder.take_turn().await.expect("the holder takes the turn"), land_queue::Take::Taken);
  let remote = QueueRemote::new(&outside);
  let registry = RuntimeHooks::new();
  let mut run = Box::pin(queued_landing(&ctx, &registry, home, &landed_sha, &remote, CADENCE));
  wait_for_entry(&site, &owner_key, 601, &mut run).await;

  git_ok(&outside, &["fetch", "-q", "origin", "task"]);
  git_ok(&outside, &["push", "-q", "origin", "refs/remotes/origin/task:refs/heads/main"]);
  git_ok(&outside, &["reset", "--hard", "FETCH_HEAD"]);
  commit(&outside, "later-main.txt", "later main change\n");
  git_ok(&outside, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
  let later_tip = head(&outside);
  assert_ne!(landed_sha, later_tip, "main has a later commit after the task's landed commit");

  let (released, end) = tokio::join!(holder.release(), run);
  released.expect("the holder releases the turn");
  let landed = landed_record(end, "the queued landing");
  assert_eq!(landed.state, STATE_LANDED_NO_CI);
  assert_eq!(landed.sha, landed_sha, "the record names the task commit that reached main");
  assert_eq!(landed.base_before.as_deref(), Some(base_before.as_str()), "the record names its first parent");
  assert_eq!(git_async(&outside, &["rev-parse", "origin/main"]).await.expect("main reads"), later_tip);
  assert!(site.read().await.expect("the queue reads").entries.is_empty(), "the queue entry is released");
}

/// A queued command's record is written only while the session's record still names its head, so a stale command
/// never overwrites the record of the newer call that replaced it.
#[test]
fn a_queued_record_never_overwrites_a_newer_calls_record() {
  let session = tempfile::tempdir().expect("temporary directory is available");
  let mut ctx = landing_ctx(session.path(), "task");
  ctx.session_dir = session.path().to_path_buf();
  write_landing_record(&ctx.session_dir, &queue_record(801, "newer-sha")).expect("the newer record is written");
  assert!(
    !write_queued_record(&ctx.session_dir, "queued-sha", &queue_record(801, "queued-sha"))
      .expect("the stale write reads"),
    "a stale command's record is not written"
  );
  let kept = read_landing_record(&ctx.session_dir).expect("the record reads").expect("the record exists");
  assert_eq!(kept.sha, "newer-sha", "the newer call's record stays");
  assert!(
    write_queued_record(&ctx.session_dir, "newer-sha", &queue_record(801, "newer-sha"))
      .expect("the current write reads"),
    "the current command's record is written"
  );
}

/// The scratch worktrees the home holds: one entry per worktree directory that a queued landing has not removed.
fn scratch_worktrees(home: &Path) -> Vec<PathBuf> {
  let root = landing_worktree::root_in(home);
  match fs::read_dir(&root) {
    Ok(entries) => entries.map(|entry| entry.expect("the scratch entry reads").path()).collect(),
    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
    Err(error) => panic!("{} cannot be read: {error}", root.display()),
  }
}

/// A gated task whose one pushed commit sits in the session worktree `work`, with the commit's waiting record in
/// the session's landing record. The task's repository fetches the commit, as the repository that a production
/// worktree is cut from holds it. Returns the profile home, the session worktree and the queued sha.
async fn queued_task(root: &Path, session_id: &str) -> (PathBuf, PathBuf, String) {
  queued_task_changed(root, session_id, |_| {}).await
}

/// A queued task whose clone takes `change` before the head is recorded. The change amends the task's one commit, so
/// the head is a single commit ahead of main and needs no squash text.
async fn queued_task_changed(root: &Path, session_id: &str, change: impl FnOnce(&Path)) -> (PathBuf, PathBuf, String) {
  queued_task_in(gated_repo(root, "main"), root, session_id, change).await
}

/// A queued task on `repo`, with the clone and session `queued_task_changed` gives it.
async fn queued_task_in(
  repo: PathBuf,
  root: &Path,
  session_id: &str,
  change: impl FnOnce(&Path),
) -> (PathBuf, PathBuf, String) {
  let origin_url = format!("file://{}", root.join("origin.git").display());
  git_ok(&repo, &["remote", "set-url", "origin", &origin_url]);
  let work = task_clone(root, "task");
  change(&work);
  git_ok(&work, &["push", "-q", "--force", "origin", "task"]);
  git_ok(&repo, &["fetch", "-q", "origin", "task"]);
  let home = root.join("home");
  fs::create_dir_all(&home).expect("the home is created");
  write_task_session(&home, session_id, &repo, &work, "task");
  let ctx = TaskLanding::load(&home, session_id, &test_config(&home)).await.expect("the task session loads");
  let sha = head(&work);
  write_landing_record(&ctx.session_dir, &queue_record(701, &sha)).expect("the landing record is written");
  (home, work, sha)
}

/// A queued landing takes its turn and publishes its commit rebased onto the main that moved while it waited,
/// although `change` alters the session's worktree first. The holder keeps the turn until the change and the move
/// are made.
async fn queued_landing_publishes_past_a_session_worktree_change(session_id: &str, change: impl FnOnce(&Path)) {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, work, sha) = queued_task(root.path(), session_id).await;
  let ctx = TaskLanding::load(&home, session_id, &test_config(&home)).await.expect("the task session loads");
  let holder_work = task_clone(root.path(), "holder");
  let outside = task_clone(root.path(), "outside");
  let site = land_queue::Site::new(work.clone());
  let owner_key = land_queue::owner_token(session_id).expect("the session id names a token");
  let holder_site = land_queue::Site::new(holder_work.clone());
  let main_tip = git_async(&holder_work, &["rev-parse", "origin/main"]).await.expect("the main tip reads");
  let mut holder = land_queue::Claim::direct(&holder_site, 700, &main_tip);
  assert_eq!(holder.take_turn().await.expect("the holder takes the turn"), land_queue::Take::Taken);
  let remote = QueueRemote::new(&outside);
  let registry = RuntimeHooks::new();
  let mut run = Box::pin(queued_landing(&ctx, &registry, &home, &sha, &remote, CADENCE));
  wait_for_entry(&site, &owner_key, 701, &mut run).await;
  change(&work);
  let session_head = head(&work);
  let session_status = git_async(&work, &["status", "--porcelain"]).await.expect("the status reads");
  let moved = push_main_commit(&outside).await.expect("the other landing moves main");

  let (released, end) = tokio::join!(holder.release(), run);
  released.expect("the holder releases the turn");
  let record = landed_record(end, "the queued landing");
  assert_eq!(record.state, STATE_LANDED);
  assert_ne!(record.sha, sha, "the commit is published rebased onto the moved main");
  let stored = read_landing_record(&ctx.session_dir).expect("the record reads").expect("the record is written");
  assert_eq!(stored, record, "landing.json holds the verdict that the queued landing returned");
  let main = git_async(&outside, &["ls-remote", "origin", "refs/heads/main"]).await.expect("main reads");
  assert_eq!(main.split_whitespace().next(), Some(record.sha.as_str()), "the landed commit is main's tip");
  let subjects = main_subjects(&work).await;
  assert!(subjects.contains(&"task.txt".to_string()), "{subjects:?}");
  let ancestry = Command::new("git")
    .arg("-C")
    .arg(&work)
    .args(["merge-base", "--is-ancestor", &moved, &record.sha])
    .status()
    .expect("git runs");
  assert!(ancestry.success(), "the outside commit stays under the landing");
  let branch = git_async(&work, &["ls-remote", "origin", "refs/heads/task"]).await.expect("the branch reads");
  assert_eq!(
    branch.split_whitespace().next(),
    Some(record.sha.as_str()),
    "origin's task branch holds the landed commit"
  );
  let view = site.read().await.expect("the queue reads");
  assert!(view.turn.is_none() && view.entries.is_empty(), "the publish removed the turn and the entry");
  assert_eq!(head(&work), session_head, "the session's worktree keeps its head");
  assert_eq!(git_async(&work, &["status", "--porcelain"]).await.expect("the status reads"), session_status);
  assert!(scratch_worktrees(&home).is_empty(), "the scratch worktree is removed: {:?}", scratch_worktrees(&home));
  // A repeat call on the head that main holds reads the landed record back, with no body arguments. The head is the
  // queued commit, whose change main holds under the rebased sha. A head with a commit of its own is not read back.
  if session_head == sha {
    let repeat = land_in(&ctx, &registry, &home, &LandOptions::default(), &remote)
      .await
      .expect("the repeat call reads the landing back");
    assert_eq!(repeat, record, "the repeat call returns the landed record");
  }
  let reads = remote.worktrees.lock().expect("the worktrees lock").clone();
  assert!(!reads.is_empty(), "the CI read ran");
  for read in reads {
    assert!(read.starts_with(landing_worktree::root_in(&home)), "CI ran in {}, not a scratch worktree", read.display());
  }
}

#[tokio::test]
#[ignore = "integration"]
async fn a_queued_landing_publishes_past_uncommitted_edits_in_the_session_worktree() {
  queued_landing_publishes_past_a_session_worktree_change(SESSION_EDIT, |work| {
    fs::write(work.join("task.txt"), "an uncommitted edit\n").expect("the edit is written");
  })
  .await;
}

#[tokio::test]
#[ignore = "integration"]
async fn a_queued_landing_publishes_past_a_new_commit_in_the_session_worktree() {
  queued_landing_publishes_past_a_session_worktree_change(SESSION_NEW_COMMIT, |work| {
    commit(work, "two.txt", "two\n");
  })
  .await;
}

const SESSION_REVIEW_START: &str = "00000000-0000-4000-8000-000000000060";
const SESSION_REVIEW_MOVED: &str = "00000000-0000-4000-8000-000000000061";
const SESSION_REVIEW_AMENDED: &str = "00000000-0000-4000-8000-000000000062";
const SESSION_QUEUED_SHA: &str = "00000000-0000-4000-8000-000000000063";
const SESSION_QUEUED_NO_RECORD: &str = "00000000-0000-4000-8000-000000000064";
const SESSION_REVIEW_REBASED: &str = "00000000-0000-4000-8000-000000000065";
const SESSION_REVIEW_CONFLICT: &str = "00000000-0000-4000-8000-000000000066";
const SESSION_FINAL_REBASED: &str = "00000000-0000-4000-8000-000000000076";
const SESSION_FINAL_REBASED_EXTRA: &str = "00000000-0000-4000-8000-000000000077";

/// Moves main by one commit that writes `file` as `content`, the way another task's landing moves it.
async fn push_main_writing(outside: &Path, file: &str, content: &str) {
  git_ok(outside, &["fetch", "-q", "origin", "main"]);
  git_ok(outside, &["checkout", "-q", "--detach", "origin/main"]);
  commit(outside, file, content);
  git_ok(outside, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
}

/// The review start a repo review run's record holds for the queued head `sha`.
fn review_start(sha: &str) -> crate::landing_caller::ReviewStart {
  crate::landing_caller::ReviewStart { run_id: "synthetic-review".to_string(), sha: sha.to_string(), started_at: None }
}

fn review_guard(sha: &str) -> crate::landing_caller::ReviewGuard {
  crate::landing_caller::ReviewGuard { start: Some(review_start(sha)), ..Default::default() }
}

/// The run record of a repo review run that holds no review start, as a token-bound call of `land` sees it.
fn review_run_without_start(session_id: &str, repo: &Path) -> run_records::RunRecord {
  serde_json::from_value(serde_json::json!({
    "id": "synthetic-review-run",
    "session_id": session_id,
    "kind": "review",
    "review_of_run_id": "synthetic-work-run",
    "repo_path": repo.display().to_string(),
    "work_commits": 1,
  }))
  .expect("the review run record parses")
}

/// A repo review run lands the head its first review recorded: `land_in` passes the review-start check on that head,
/// its own rebase rewrites the branch, and the queued landing of the rewritten head — the sha the landing record
/// names, not the review start — completes the write.
#[tokio::test]
#[ignore = "integration"]
async fn a_review_landing_passes_the_recorded_head_and_its_rebase_lands_queued() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let repo = synthetic_queue_repo(root.path(), "main");
  let origin_url = format!("file://{}", root.path().join("origin.git").display());
  git_ok(&repo, &["remote", "set-url", "origin", &origin_url]);
  let work = task_clone(root.path(), "task");
  let home = root.path().join("home");
  fs::create_dir_all(&home).expect("the home is created");
  write_task_session(&home, SESSION_REVIEW_START, &repo, &work, "task");
  let mut ctx =
    TaskLanding::load(&home, SESSION_REVIEW_START, &test_config(&home)).await.expect("the task session loads");
  let (owner, _) = stub_owner(&home, &work, SESSION_REVIEW_START);
  ctx.queue_program = owner.program.clone();
  let sha = head(&work);
  let options = LandOptions { review: review_guard(&sha), ..LandOptions::default() };
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  push_main_commit(&outside).await.expect("main moves before the landing");

  let waiting = land_in(&ctx, &RuntimeHooks::new(), &home, &options, &remote)
    .await
    .expect("the recorded head passes the review-start check and the landing is armed");
  assert_eq!(waiting.state, STATE_WAITING, "{waiting:?}");
  assert_ne!(waiting.sha, sha, "the landing's rebase rewrote the head the review recorded");
  // The clones share origin, not an object store: the rewritten head reaches the repo the queued worktree is cut
  // from the way `queued_task` delivers its recorded head.
  git_ok(&work, &["push", "-q", "--force", "origin", "task"]);
  git_ok(&repo, &["fetch", "-q", "origin", "task"]);
  let landed = land_scripted(&home, &ctx, &waiting.sha, &remote).await;
  assert_eq!(landed.state, STATE_LANDED_NO_CI, "the queued landing of the rewritten head lands: {landed:?}");
  let main = git_async(&outside, &["ls-remote", "origin", "refs/heads/main"]).await.expect("main reads");
  assert_eq!(main.split_whitespace().next(), Some(landed.sha.as_str()), "the landed commit is main's tip");
}

/// The review-start check of `land_in` on a moved head with a new change: a commit after the review started, and an
/// amend that rewrites the head while the commit count stays, each record the head as `review-needed` and leave main
/// and the branch as they are. The record names the recorded start. A repeat call on that head records it again with
/// the round count of the first call.
async fn review_landing_records_a_moved_head_for_review(session_id: &str, move_head: impl FnOnce(&Path)) {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, work, sha) = queued_task(root.path(), session_id).await;
  let mut ctx = TaskLanding::load(&home, session_id, &test_config(&home)).await.expect("the task session loads");
  let (owner, _) = stub_owner(root.path(), &work, session_id);
  ctx.queue_program = owner.program.clone();
  move_head(&work);
  let moved = head(&work);
  assert_ne!(moved, sha, "the head moved after the review recorded its start");
  let options = LandOptions { review: review_guard(&sha), ..LandOptions::default() };
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let main_before = git_async(&outside, &["ls-remote", "origin", "refs/heads/main"]).await.expect("main reads");

  let record = land_in(&ctx, &RuntimeHooks::new(), &home, &options, &remote)
    .await
    .expect("a head with a new change is recorded for a new review");
  assert_eq!(record.state, STATE_REVIEW_NEEDED, "{record:?}");
  assert_eq!(record.sha, moved, "the record names the moved head");
  let text = record.error.as_deref().unwrap_or_default();
  assert!(text.contains(&sha), "the record names the review start: {text}");
  let main_after = git_async(&outside, &["ls-remote", "origin", "refs/heads/main"]).await.expect("main reads");
  assert_eq!(main_after, main_before, "main is untouched");
  let stored = read_landing_record(&ctx.session_dir).expect("the record reads");
  assert_eq!(stored.map(|stored| (stored.state, stored.sha)), Some((STATE_REVIEW_NEEDED.to_string(), moved)));
  assert_eq!(record.fix_rounds, 1, "the first call opens the chain's first round: {record:?}");
  let repeat = land_in(&ctx, &RuntimeHooks::new(), &home, &options, &remote)
    .await
    .expect("a repeat call on the recorded head records it again");
  assert_eq!(repeat.state, STATE_REVIEW_NEEDED, "{repeat:?}");
  assert_eq!(repeat.sha, record.sha, "{repeat:?}");
  assert_eq!(repeat.fix_rounds, 1, "a repeat call on the same head opens no round: {repeat:?}");
}

#[tokio::test]
#[ignore = "integration"]
async fn a_review_landing_records_a_commit_made_after_the_review_for_review() {
  review_landing_records_a_moved_head_for_review(SESSION_REVIEW_MOVED, |work| commit(work, "late.txt", "late\n")).await;
}

#[tokio::test]
#[ignore = "integration"]
async fn a_review_landing_records_a_head_amended_after_the_review_for_review() {
  review_landing_records_a_moved_head_for_review(SESSION_REVIEW_AMENDED, |work| {
    fs::write(work.join("task.txt"), "amended\n").expect("the file is written");
    git_ok(work, &["add", "task.txt"]);
    git_ok(work, &["commit", "-q", "--amend", "--no-edit"]);
  })
  .await;
}

/// A review run rebases the reviewed commit onto a main that moved, as the review step tells it. The landing reads the
/// rebased head against the reviewed one: its tree is the clean merge of the reviewed change onto the moved main, so the
/// review-start check passes and the landing arms.
#[tokio::test]
#[ignore = "integration"]
async fn a_review_landing_accepts_the_reviewed_change_rebased_onto_a_moved_main() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let repo = synthetic_queue_repo(root.path(), "main");
  let origin_url = format!("file://{}", root.path().join("origin.git").display());
  git_ok(&repo, &["remote", "set-url", "origin", &origin_url]);
  let work = task_clone(root.path(), "task");
  let home = root.path().join("home");
  fs::create_dir_all(&home).expect("the home is created");
  write_task_session(&home, SESSION_REVIEW_REBASED, &repo, &work, "task");
  let mut ctx =
    TaskLanding::load(&home, SESSION_REVIEW_REBASED, &test_config(&home)).await.expect("the task session loads");
  let (owner, _) = stub_owner(&home, &work, SESSION_REVIEW_REBASED);
  ctx.queue_program = owner.program.clone();
  let reviewed = head(&work);
  let options = LandOptions { review: review_guard(&reviewed), ..LandOptions::default() };
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  push_main_writing(&outside, "main.txt", "main\n").await;
  git_ok(&work, &["fetch", "-q", "origin"]);
  git_ok(&work, &["rebase", "-q", "origin/main"]);
  let rebased = head(&work);
  assert_ne!(rebased, reviewed, "the review run's rebase rewrote the reviewed commit");

  let waiting = land_in(&ctx, &RuntimeHooks::new(), &home, &options, &remote)
    .await
    .expect("a clean rebase of the reviewed change passes the review-start check");
  assert_eq!(waiting.state, STATE_WAITING, "{waiting:?}");
  assert_eq!(waiting.sha, rebased, "the landing arms the rebased head");
}

/// Commits `file` with its author and committer dates at `author_secs` Unix seconds, as a run made at that time.
/// A rebase keeps author dates and rewrites committer dates, so a rebased commit's author date still reads as made at
/// that time.
fn commit_authored_at(repo: &Path, file: &str, content: &str, author_secs: i64) {
  fs::write(repo.join(file), content).expect("the file is written");
  git_ok(repo, &["add", "."]);
  let status = Command::new("git")
    .arg("-C")
    .arg(repo)
    .args(["-c", "user.name=Synthetic", "-c", "user.email=synthetic@example.test"])
    .args(["commit", "-q", "-m", file])
    .env("GIT_AUTHOR_DATE", format!("@{author_secs} +0000"))
    .env("GIT_COMMITTER_DATE", format!("@{author_secs} +0000"))
    .status()
    .expect("git commits");
  assert!(status.success(), "the commit of {file} failed");
}

/// The review guard of a repo review run that started at `started` and reviewed the head `sha`.
fn review_guard_started(sha: &str, started: UtcDateTime) -> crate::landing_caller::ReviewGuard {
  let start = crate::landing_caller::ReviewStart {
    run_id: "synthetic-review".to_string(),
    sha: sha.to_string(),
    started_at: Some(started),
  };
  crate::landing_caller::ReviewGuard { start: Some(start), ..Default::default() }
}

/// A chain at its last fix round, whose review run repaired the reviewed head after its start and then rebased the
/// branch onto a main that moved. `extra` adds a commit that another run made before the review started.
struct RebasedRepair {
  home: PathBuf,
  ctx: TaskLanding,
  work: PathBuf,
  outside: PathBuf,
  options: LandOptions,
  rebased: String,
}

async fn rebased_last_round_repair(root: &Path, session_id: &str, extra: bool) -> RebasedRepair {
  let repo = synthetic_queue_repo(root, "main");
  let origin_url = format!("file://{}", root.join("origin.git").display());
  git_ok(&repo, &["remote", "set-url", "origin", &origin_url]);
  let work = task_clone(root, "task");
  let home = root.join("home");
  fs::create_dir_all(&home).expect("the home is created");
  write_task_session(&home, session_id, &repo, &work, "task");
  let ctx = TaskLanding::load(&home, session_id, &test_config(&home)).await.expect("the task session loads");
  let reviewed = head(&work);
  let last_round = LandingRecord {
    state: STATE_REVIEW_NEEDED.to_string(),
    fix_rounds: MAX_FIX_ROUNDS,
    ..queue_record(704, &reviewed)
  };
  write_landing_record(&ctx.session_dir, &last_round).expect("the chain's last record is written");

  let started = UtcDateTime::now();
  let secs = started.into_inner().unix_timestamp();
  if extra {
    commit_authored_at(&work, "other.txt", "other\n", secs - 60);
  }
  commit_authored_at(&work, "repair.txt", "repair\n", secs + 60);
  let outside = task_clone(root, "outside");
  push_main_writing(&outside, "main.txt", "main\n").await;
  git_ok(&work, &["fetch", "-q", "origin"]);
  git_ok(&work, &["rebase", "-q", "origin/main"]);
  let rebased = head(&work);
  let options = LandOptions { review: review_guard_started(&reviewed, started), ..LandOptions::default() };
  RebasedRepair { home, ctx, work, outside, options, rebased }
}

/// The review run's repair of a last-round head, rebased onto a moved main, is the chain's final review: the record is
/// `final-review-needed` on the rebased head, the run makes no commit, and nothing is pushed.
#[tokio::test]
#[ignore = "integration"]
async fn a_last_round_repair_rebased_onto_a_moved_main_takes_the_final_review() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let repair = rebased_last_round_repair(root.path(), SESSION_FINAL_REBASED, false).await;
  let remote = QueueRemote::new(&repair.outside);
  let tip = main_tip(&repair.work).await;

  let review = land_in(&repair.ctx, &RuntimeHooks::new(), &repair.home, &repair.options, &remote)
    .await
    .expect("the rebased repair takes the chain's final review");
  assert_eq!(review.state, STATE_FINAL_REVIEW_NEEDED, "{review:?}");
  assert_eq!(review.sha, repair.rebased, "the final review reads the rebased head");
  assert_eq!(review.fix_rounds, MAX_FIX_ROUNDS, "{review:?}");
  assert!(review.final_step_taken, "{review:?}");
  assert_eq!(head(&repair.work), repair.rebased, "the final review makes no commit");
  assert_eq!(main_tip(&repair.work).await, tip, "nothing is pushed");
  let stored = read_landing_record(&repair.ctx.session_dir).expect("the record reads").expect("the record is written");
  assert_eq!(stored, review, "landing.json holds the final review");
}

/// A commit that another run made before the review started is not the review's move, also after the landing rebases it:
/// the rebased head is refused past the chain's last fix round, and nothing is pushed.
#[tokio::test]
#[ignore = "integration"]
async fn a_rebased_last_round_head_with_another_runs_commit_is_refused_past_the_fix_rounds() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let repair = rebased_last_round_repair(root.path(), SESSION_FINAL_REBASED_EXTRA, true).await;
  let remote = QueueRemote::new(&repair.outside);
  let tip = main_tip(&repair.work).await;

  let refused = land_in(&repair.ctx, &RuntimeHooks::new(), &repair.home, &repair.options, &remote)
    .await
    .expect_err("a head with another run's commit is refused");
  let message = format!("{refused:#}");
  assert!(message.contains("fix rounds are used up"), "{message}");
  assert_eq!(main_tip(&repair.work).await, tip, "nothing is pushed");
}

/// A review run that resolves a rebase conflict writes a head whose tree the clean merge does not give. The head is
/// recorded as `review-needed`, so the server queues a new review of it, and main stays as it was.
#[tokio::test]
#[ignore = "integration"]
async fn a_review_landing_records_a_conflict_resolution_for_review() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let repo = synthetic_queue_repo(root.path(), "main");
  let origin_url = format!("file://{}", root.path().join("origin.git").display());
  git_ok(&repo, &["remote", "set-url", "origin", &origin_url]);
  let work = task_clone(root.path(), "task");
  let home = root.path().join("home");
  fs::create_dir_all(&home).expect("the home is created");
  write_task_session(&home, SESSION_REVIEW_CONFLICT, &repo, &work, "task");
  let mut ctx =
    TaskLanding::load(&home, SESSION_REVIEW_CONFLICT, &test_config(&home)).await.expect("the task session loads");
  let (owner, _) = stub_owner(&home, &work, SESSION_REVIEW_CONFLICT);
  ctx.queue_program = owner.program.clone();
  let reviewed = head(&work);
  let options = LandOptions { review: review_guard(&reviewed), ..LandOptions::default() };
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  // Main and the task both write task.txt, so the review run's rebase conflicts.
  push_main_writing(&outside, "task.txt", "main side\n").await;
  git_ok(&work, &["fetch", "-q", "origin"]);
  let conflict =
    Command::new("git").arg("-C").arg(&work).args(["rebase", "-q", "origin/main"]).output().expect("git runs");
  assert!(!conflict.status.success(), "the reviewed task.txt conflicts with main's");
  fs::write(work.join("task.txt"), "resolved\n").expect("the resolution is written");
  git_ok(&work, &["add", "task.txt"]);
  git_ok(&work, &["-c", "core.editor=true", "rebase", "--continue"]);
  let resolved = head(&work);
  assert_ne!(resolved, reviewed, "the resolution commit replaces the reviewed commit");
  let main_before = git_async(&outside, &["ls-remote", "origin", "refs/heads/main"]).await.expect("main reads");

  let record = land_in(&ctx, &RuntimeHooks::new(), &home, &options, &remote)
    .await
    .expect("a resolved conflict is recorded for a new review");
  assert_eq!(record.state, STATE_REVIEW_NEEDED, "{record:?}");
  assert_eq!(record.sha, resolved, "the record names the resolved head");
  let main_after = git_async(&outside, &["ls-remote", "origin", "refs/heads/main"]).await.expect("main reads");
  assert_eq!(main_after, main_before, "main is untouched");
}

const SESSION_REPLAY_CHAIN: &str = "00000000-0000-4000-8000-000000000070";
const SESSION_UNREAD_LINE: &str = "00000000-0000-4000-8000-000000000071";
const SESSION_UNREAD_LINE_FEWER: &str = "00000000-0000-4000-8000-000000000072";
const SESSION_UNAPPROVED_MOVE: &str = "00000000-0000-4000-8000-000000000073";

/// A task whose one commit changes `task.txt`, with the head that its first review started at, `first`.
struct ReviewTask {
  home: PathBuf,
  work: PathBuf,
  outside: PathBuf,
  ctx: TaskLanding,
  remote: QueueRemote,
  first: String,
}

/// Sets up a `ReviewTask` on a synthetic queue repo. Main moves through the `outside` clone.
async fn review_task(root: &Path, session_id: &str) -> ReviewTask {
  let repo = synthetic_queue_repo(root, "main");
  let origin_url = format!("file://{}", root.join("origin.git").display());
  git_ok(&repo, &["remote", "set-url", "origin", &origin_url]);
  let work = task_clone(root, "task");
  let home = root.join("home");
  fs::create_dir_all(&home).expect("the home is created");
  write_task_session(&home, session_id, &repo, &work, "task");
  let mut ctx = TaskLanding::load(&home, session_id, &test_config(&home)).await.expect("the task session loads");
  let (owner, _) = stub_owner(&home, &work, session_id);
  ctx.queue_program = owner.program.clone();
  let first = head(&work);
  let outside = task_clone(root, "outside");
  let remote = QueueRemote::new(&outside);
  ReviewTask { home, work, outside, ctx, remote, first }
}

/// Rewrites the task's one commit to hold `content` in `task.txt`, the way a session amends its head.
fn amend_task(work: &Path, content: &str) {
  fs::write(work.join("task.txt"), content).expect("the file is written");
  git_ok(work, &["add", "task.txt"]);
  git_ok(work, &["commit", "-q", "--amend", "--no-edit"]);
}

/// A task whose first review started at `first` and found the head moved, and whose second review approved the moved
/// head `approved` and armed its landing. The queue then rebased `approved` onto a main that moved, to `rebased`, and
/// recorded that head as `ci-failed` with `fix_rounds` rounds, keeping `approved` as the approved change.
struct RebasedApproval {
  task: ReviewTask,
  approved: String,
  rebased: String,
}

async fn approved_then_rebased_by_queue(root: &Path, session_id: &str, fix_rounds: i64) -> RebasedApproval {
  let task = review_task(root, session_id).await;
  amend_task(&task.work, "amended\n");
  let moved = head(&task.work);
  assert_ne!(moved, task.first, "the head moved after the first review started");
  let first_options = LandOptions { review: review_guard(&task.first), ..LandOptions::default() };
  let moved_record = land_in(&task.ctx, &RuntimeHooks::new(), &task.home, &first_options, &task.remote)
    .await
    .expect("a head with a new change is recorded for a new review");
  assert_eq!(moved_record.state, STATE_REVIEW_NEEDED, "{moved_record:?}");
  assert_eq!(moved_record.approved_sha, None, "a review that moved the head approves nothing: {moved_record:?}");

  let approving = LandOptions { review: review_guard(&moved), ..LandOptions::default() };
  let waiting = land_in(&task.ctx, &RuntimeHooks::new(), &task.home, &approving, &task.remote)
    .await
    .expect("the second review approves the moved head and arms its landing");
  assert_eq!(waiting.state, STATE_WAITING, "{waiting:?}");
  assert_eq!(waiting.approved_sha.as_deref(), Some(moved.as_str()), "{waiting:?}");

  push_main_writing(&task.outside, "main.txt", "main\n").await;
  git_ok(&task.work, &["fetch", "-q", "origin"]);
  git_ok(&task.work, &["rebase", "-q", "origin/main"]);
  let rebased = head(&task.work);
  assert_ne!(rebased, moved, "the queue's rebase moved the approved head");
  let failed = LandingRecord { state: STATE_CI_FAILED.to_string(), sha: rebased.clone(), fix_rounds, ..waiting };
  write_landing_record(&task.ctx.session_dir, &failed).expect("the failed check is recorded");
  RebasedApproval { task, approved: moved, rebased }
}

/// The failed check of an approved change's clean rebase passes again: a later review of the chain copies the first
/// review's start, which the rebased head no longer holds, and its landing still goes on with no fix round and no new
/// review, because the head is the clean rebase of the change that the second review approved.
#[tokio::test]
#[ignore = "integration"]
async fn a_landing_of_an_approved_changes_clean_rebase_goes_on_after_its_failed_check_passes_again() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let chain = approved_then_rebased_by_queue(root.path(), SESSION_REPLAY_CHAIN, 2).await;
  let task = &chain.task;
  let options = LandOptions { review: review_guard(&task.first), ..LandOptions::default() };

  let waiting = land_in(&task.ctx, &RuntimeHooks::new(), &task.home, &options, &task.remote)
    .await
    .expect("the clean rebase of the approved change passes the review-start check");
  assert_eq!(waiting.state, STATE_WAITING, "{waiting:?}");
  assert_eq!(waiting.sha, chain.rebased, "the landing arms the rebased head: {waiting:?}");
  assert_eq!(waiting.fix_rounds, 2, "the landing opens no fix round: {waiting:?}");
  assert_eq!(waiting.approved_sha.as_deref(), Some(chain.approved.as_str()), "{waiting:?}");
}

/// A head with one line that no review read is a new change: the chain refuses it at its second fix round, and at
/// fewer rounds it is recorded for a new review that keeps the approved change.
#[tokio::test]
#[ignore = "integration"]
async fn a_head_with_one_unread_line_is_refused_at_two_fix_rounds_and_reviewed_at_fewer() {
  let spent_root = tempfile::tempdir().expect("temporary directory is available");
  let spent = approved_then_rebased_by_queue(spent_root.path(), SESSION_UNREAD_LINE, 2).await;
  amend_task(&spent.task.work, "amended\nunread\n");
  let options = LandOptions { review: review_guard(&spent.task.first), ..LandOptions::default() };
  let refused = land_in(&spent.task.ctx, &RuntimeHooks::new(), &spent.task.home, &options, &spent.task.remote).await;
  let message = format!("{:#}", refused.expect_err("a change past the last fix round is refused"));
  assert!(message.contains("fix rounds are used up"), "{message}");

  let fewer_root = tempfile::tempdir().expect("temporary directory is available");
  let fewer = approved_then_rebased_by_queue(fewer_root.path(), SESSION_UNREAD_LINE_FEWER, 1).await;
  amend_task(&fewer.task.work, "amended\nunread\n");
  let options = LandOptions { review: review_guard(&fewer.task.first), ..LandOptions::default() };
  let record = land_in(&fewer.task.ctx, &RuntimeHooks::new(), &fewer.task.home, &options, &fewer.task.remote)
    .await
    .expect("a head with one unread line gets a review while a round is left");
  assert_eq!(record.state, STATE_REVIEW_NEEDED, "{record:?}");
  assert_eq!(record.fix_rounds, 2, "the unread line opens the last round: {record:?}");
  assert_eq!(record.approved_sha.as_deref(), Some(fewer.approved.as_str()), "{record:?}");
}

/// A review that moved its head and did not approve it leaves no approval: the clean rebase of that head is not
/// approved either, so it is a moved head of the chain, and it gets a review and a round.
#[tokio::test]
#[ignore = "integration"]
async fn a_moved_head_no_review_approved_is_not_approved_by_its_clean_rebase() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let task = review_task(root.path(), SESSION_UNAPPROVED_MOVE).await;
  amend_task(&task.work, "amended\n");
  let options = LandOptions { review: review_guard(&task.first), ..LandOptions::default() };
  let moved = land_in(&task.ctx, &RuntimeHooks::new(), &task.home, &options, &task.remote)
    .await
    .expect("the moved head is recorded for a review");
  assert_eq!(moved.state, STATE_REVIEW_NEEDED, "{moved:?}");
  assert_eq!(moved.approved_sha, None, "{moved:?}");

  push_main_writing(&task.outside, "main.txt", "main\n").await;
  git_ok(&task.work, &["fetch", "-q", "origin"]);
  git_ok(&task.work, &["rebase", "-q", "origin/main"]);
  let rebased = head(&task.work);
  let record = land_in(&task.ctx, &RuntimeHooks::new(), &task.home, &options, &task.remote)
    .await
    .expect("the clean rebase of an unapproved head is recorded for a review");
  assert_eq!(record.state, STATE_REVIEW_NEEDED, "{record:?}");
  assert_eq!(record.sha, rebased, "{record:?}");
  assert_eq!(record.fix_rounds, 2, "the rebase is the chain's second round: {record:?}");
  assert_eq!(record.approved_sha, None, "{record:?}");
}

/// A `land queue run` lands only the head the session's landing record names: a `--sha` that names any other commit,
/// and a session that holds no landing record at all, are each refused before a scratch worktree exists.
#[tokio::test]
#[ignore = "integration"]
async fn a_queued_landing_runs_only_the_sha_the_landing_record_names() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, work, sha) = queued_task(root.path(), SESSION_QUEUED_SHA).await;
  let ctx = TaskLanding::load(&home, SESSION_QUEUED_SHA, &test_config(&home)).await.expect("the task session loads");
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let other = git_async(&work, &["rev-parse", "HEAD~1"]).await.expect("the parent reads");

  let error = queued_landing(&ctx, &RuntimeHooks::new(), &home, &other, &remote, CADENCE)
    .await
    .err()
    .expect("a sha the record does not name is refused");
  let text = format!("{error:#}");
  assert!(text.contains(&sha), "the refusal names the recorded head: {text}");
  assert!(text.contains(&other), "the refusal names the called sha: {text}");
  assert!(scratch_worktrees(&home).is_empty(), "no scratch worktree is made: {:?}", scratch_worktrees(&home));
  let stored = read_landing_record(&ctx.session_dir).expect("the record reads").expect("the record is written");
  assert_eq!(stored.sha, sha, "the waiting record is untouched");

  // A session whose landing record does not exist refuses the same way.
  let repo = root.path().join("repo");
  let work2 = task_clone(root.path(), "task2");
  let home2 = root.path().join("home2");
  fs::create_dir_all(&home2).expect("the second home is created");
  write_task_session(&home2, SESSION_QUEUED_NO_RECORD, &repo, &work2, "task2");
  let ctx2 =
    TaskLanding::load(&home2, SESSION_QUEUED_NO_RECORD, &test_config(&home2)).await.expect("the second session loads");
  let error = queued_landing(&ctx2, &RuntimeHooks::new(), &home2, &sha, &remote, CADENCE)
    .await
    .err()
    .expect("a session with no landing record is refused");
  assert!(format!("{error:#}").contains("holds no landing record"), "{error:#}");
  assert!(scratch_worktrees(&home2).is_empty(), "no scratch worktree is made");
}

#[tokio::test]
#[ignore = "integration"]
async fn a_queued_landing_writes_a_red_head_and_records_its_new_failure() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, work, sha) = queued_task(root.path(), SESSION_CI_FAILED).await;
  let ctx = TaskLanding::load(&home, SESSION_CI_FAILED, &test_config(&home)).await.expect("the task session loads");
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let red = synthetic_run("rust-test", "push", Some("failure"));
  remote.fails(&sha, &red, &["land::tests::breaks"]);
  remote.script(&sha, vec![synthetic_runs(std::slice::from_ref(&red))]);
  let end = queued_landing(&ctx, &RuntimeHooks::new(), &home, &sha, &remote, CADENCE).await;
  let record = landed_record(end, "the queued landing");
  assert_eq!(record.state, STATE_CI_FAILED);
  assert!(record.pushed_at.is_some(), "the red head is written before its CI is read");
  assert!(main_subjects(&outside).await.contains(&"task.txt".to_string()), "the red head reached main");
  assert!(scratch_worktrees(&home).is_empty(), "the scratch worktree is removed: {:?}", scratch_worktrees(&home));
  let reads = remote.worktrees.lock().expect("the worktrees lock").clone();
  assert!(!reads.is_empty(), "the CI read ran");
  for read in reads {
    assert!(read.starts_with(landing_worktree::root_in(&home)), "CI ran in {}, not a scratch worktree", read.display());
  }
  assert_eq!(head(&work), sha, "the session's worktree keeps its head");
}

const SESSION_PRE_LAND_CHECK: &str = "00000000-0000-4000-8000-000000000029";
const SESSION_PRE_LAND_PASS: &str = "00000000-0000-4000-8000-000000000030";

/// The queued write of a head whose pre-land check fails is refused on the rebased head before the write: nothing
/// reaches main, and the record is `landing-error` naming the failed test.
#[tokio::test]
#[ignore = "integration"]
async fn a_queued_write_refuses_a_head_whose_pre_land_check_fails_before_it_reaches_main() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let repo = gated_repo(root.path(), "main");
  let origin_url = format!("file://{}", root.path().join("origin.git").display());
  git_ok(&repo, &["remote", "set-url", "origin", &origin_url]);
  pre_land_script(&repo, PRE_LAND_MARKER);
  git_ok(&repo, &["push", "-q", "origin", "main"]);
  let work = task_clone(root.path(), "task");
  commit(&work, "probe.txt", "a module cycle\n");
  git_ok(&work, &["push", "-q", "--force", "origin", "task"]);
  git_ok(&repo, &["fetch", "-q", "origin", "task"]);
  let home = root.path().join("home");
  fs::create_dir_all(&home).expect("the home is created");
  write_task_session(&home, SESSION_PRE_LAND_CHECK, &repo, &work, "task");
  let ctx =
    TaskLanding::load(&home, SESSION_PRE_LAND_CHECK, &test_config(&home)).await.expect("the task session loads");
  let sha = head(&work);
  write_landing_record(&ctx.session_dir, &queue_record(702, &sha)).expect("the landing record is written");
  let outside = task_clone(root.path(), "outside");
  let main_before = git_async(&outside, &["ls-remote", "origin", "refs/heads/main"]).await.expect("main reads");
  let mut remote = QueueRemote::new(&outside);
  remote.pr_text = Some(("Pre-land check".to_string(), "Evidence.".to_string()));
  let error = queued_landing(&ctx, &RuntimeHooks::new(), &home, &sha, &remote, CADENCE)
    .await
    .err()
    .expect("the failing check refuses the queued write");
  let text = format!("{error:#}");
  assert!(text.contains("no_crate_has_a_module_cycle"), "{text}");
  let main_after = git_async(&outside, &["ls-remote", "origin", "refs/heads/main"]).await.expect("main reads");
  assert_eq!(main_after, main_before, "main is untouched");
  let stored = read_landing_record(&ctx.session_dir).expect("the record reads").expect("the record is written");
  assert_eq!(stored.state, STATE_LANDING_ERROR, "the record names the refusal");
  assert!(stored.error.as_deref().unwrap_or_default().contains("no_crate_has_a_module_cycle"), "{:?}", stored.error);
  assert_eq!(stored.pushed_at, None, "nothing reached main");
}

/// The queued write of a head whose pre-land check passes is not refused: the check runs under the turn, and the write
/// goes on to land the head on main.
#[tokio::test]
#[ignore = "integration"]
async fn a_queued_write_of_a_head_whose_pre_land_check_passes_lands_it() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let repo = gated_repo(root.path(), "main");
  let origin_url = format!("file://{}", root.path().join("origin.git").display());
  git_ok(&repo, &["remote", "set-url", "origin", &origin_url]);
  pre_land_script(&repo, "exit 0");
  git_ok(&repo, &["push", "-q", "origin", "main"]);
  let work = task_clone(root.path(), "task");
  git_ok(&repo, &["fetch", "-q", "origin", "task"]);
  let home = root.path().join("home");
  fs::create_dir_all(&home).expect("the home is created");
  write_task_session(&home, SESSION_PRE_LAND_PASS, &repo, &work, "task");
  let ctx = TaskLanding::load(&home, SESSION_PRE_LAND_PASS, &test_config(&home)).await.expect("the task session loads");
  let sha = head(&work);
  write_landing_record(&ctx.session_dir, &queue_record(703, &sha)).expect("the landing record is written");
  let outside = task_clone(root.path(), "outside");
  let mut remote = QueueRemote::new(&outside);
  remote.pr_text = Some(("Pre-land check".to_string(), "Evidence.".to_string()));
  remote.script(&sha, vec![synthetic_runs(&[])]);
  let record = land_scripted(&home, &ctx, &sha, &remote).await;
  assert_eq!(record.state, STATE_LANDED, "the passing check lets the head land: {record:?}");
  assert_eq!(main_tip(&work).await, sha, "the head is main's tip");
}

/// The task branch that a continuation starts from. Its name carries the prefix that a task dispatch gives branches.
const TASK_BRANCH: &str = "charliebot/task-1797030682-5aa9e482";
/// The continuation's own branch, cut from the task branch's tip the way a worktree is cut.
const CONTINUATION_BRANCH: &str = "charliebot/task-1797033127-66e9d6bb";
const SESSION_CONTINUATION: &str = "00000000-0000-4000-8000-000000000041";

/// A task dispatched from another task's branch, as the server cuts its worktree. The task branch holds one commit
/// that main does not, and the continuation starts at its tip, keeps that commit in its history and adds one commit of
/// its own. Main moves after both branches start, so the landing has to rebase. Returns the profile home, the
/// continuation's worktree and its tip.
async fn continuation_of_a_task_branch(root: &Path) -> (PathBuf, PathBuf, String) {
  let repo = gated_repo(root, "main");
  let origin = root.join("origin.git");
  let origin_url = format!("file://{}", origin.display());
  git_ok(&repo, &["remote", "set-url", "origin", &origin_url]);
  let origin_arg = origin.to_str().expect("the origin path is UTF-8");

  let task = root.join("task-base");
  git_ok(root, &["clone", "-q", origin_arg, task.to_str().expect("the task path is UTF-8")]);
  git_ok(&task, &["switch", "-q", "-c", TASK_BRANCH]);
  commit(&task, "task-extra.txt", "the task branch's extra commit\n");
  git_ok(&task, &["push", "-q", "-u", "origin", TASK_BRANCH]);

  let work = root.join("continuation");
  git_ok(root, &["clone", "-q", origin_arg, work.to_str().expect("the work path is UTF-8")]);
  git_ok(&work, &["config", "user.name", "Synthetic"]);
  git_ok(&work, &["config", "user.email", "synthetic@example.test"]);
  git_ok(&work, &["switch", "-q", "-c", CONTINUATION_BRANCH, &format!("origin/{TASK_BRANCH}")]);
  commit(&work, "continuation.txt", "the continuation's own commit\n");
  git_ok(&work, &["push", "-q", "-u", "origin", CONTINUATION_BRANCH]);

  // Main moves once both branches start, so the landing rebases onto it.
  commit(&repo, "main-moved.txt", "main moved\n");
  git_ok(&repo, &["push", "-q", "origin", "main"]);

  // The repository holds the continuation as a worktree cut leaves it: created at the task branch's tip, then moved to
  // the continuation's own tip.
  git_ok(&repo, &["fetch", "-q", "origin", TASK_BRANCH, CONTINUATION_BRANCH]);
  git_ok(&repo, &["branch", CONTINUATION_BRANCH, &format!("refs/remotes/origin/{TASK_BRANCH}")]);
  git_ok(
    &repo,
    &[
      "update-ref",
      &format!("refs/heads/{CONTINUATION_BRANCH}"),
      &format!("refs/remotes/origin/{CONTINUATION_BRANCH}"),
    ],
  );

  let home = root.join("home");
  fs::create_dir_all(&home).expect("the home is created");
  // The spec names the task branch as the start, and the run record names the landing base that dispatch records.
  write_session_records(&home, SESSION_CONTINUATION, &repo, &work, CONTINUATION_BRANCH, TASK_BRANCH, "origin/main");
  let tip = head(&work);
  (home, work, tip)
}

/// A task dispatched from another task's branch lands the inherited commit with its own on main. The task branch is the
/// start point and main is the landing base; the continuation delivers the whole branch, so its inherited commit is part
/// of the work.
#[tokio::test]
#[ignore = "integration"]
async fn a_task_dispatched_from_another_task_branch_lands_inherited_and_own_commits_on_main() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, _work, sha) = continuation_of_a_task_branch(root.path()).await;
  let ctx = TaskLanding::load(&home, SESSION_CONTINUATION, &test_config(&home)).await.expect("the task session loads");
  assert_eq!(ctx.base_branch, "origin/main", "the task branch is the start point, and main is the landing base");
  write_landing_record(&ctx.session_dir, &queue_record(801, &sha)).expect("the landing record is written");
  let outside = task_clone(root.path(), "outside");
  let mut remote = QueueRemote::new(&outside);
  remote.pr_text = Some(("Continuation".to_string(), "Evidence.".to_string()));
  remote.script(&sha, vec![synthetic_runs(&[])]);
  let record = land_scripted(&home, &ctx, &sha, &remote).await;
  assert_eq!(record.state, STATE_LANDED, "the continuation lands: {record:?}");
  let repo = root.path().join("repo");
  fetch_main(&repo).await;
  let files = git_async(&repo, &["ls-tree", "-r", "--name-only", "origin/main"]).await.expect("main's tree reads");
  let files: Vec<&str> = files.lines().collect();
  assert!(files.contains(&"continuation.txt"), "main holds the continuation's file: {files:?}");
  assert!(files.contains(&"task-extra.txt"), "main holds the inherited task-branch file: {files:?}");
}

const SESSION_TASK_BRANCH_RECORD: &str = "00000000-0000-4000-8000-000000000044";

/// A record that names a task branch as its landing base holds the start point, not a landing base, so the landing
/// refuses it rather than write the task branch.
#[tokio::test]
#[ignore = "integration"]
async fn a_landing_whose_record_names_a_task_branch_as_its_base_is_refused() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, work, _sha) = continuation_of_a_task_branch(root.path()).await;
  let repo = root.path().join("repo");
  write_session_records(&home, SESSION_TASK_BRANCH_RECORD, &repo, &work, CONTINUATION_BRANCH, TASK_BRANCH, TASK_BRANCH);
  let error = TaskLanding::load(&home, SESSION_TASK_BRANCH_RECORD, &test_config(&home))
    .await
    .err()
    .expect("the landing is refused");
  let message = format!("{error:#}");
  assert!(message.contains(&format!("records task branch {TASK_BRANCH} as its landing base")), "{message}");
}

const SESSION_CONTINUATION_STILL_MAIN: &str = "00000000-0000-4000-8000-000000000042";
const SESSION_CONTINUATION_WEB: &str = "00000000-0000-4000-8000-000000000043";

/// A continuation of a task branch while main has not moved. `inherit` makes the task branch's commits, which the
/// continuation starts from; the continuation then adds one commit of its own. Returns the profile home and the
/// continuation's worktree. The task session is written under the home.
async fn continuation_while_main_is_unmoved(
  root: &Path,
  session_id: &str,
  inherit: impl FnOnce(&Path),
) -> (PathBuf, PathBuf) {
  let repo = synthetic_repo(root, "main");
  let origin = root.join("origin.git");
  let origin_url = format!("file://{}", origin.display());
  git_ok(&repo, &["remote", "set-url", "origin", &origin_url]);
  let origin_arg = origin.to_str().expect("the origin path is UTF-8");

  let task = root.join("task-base");
  git_ok(root, &["clone", "-q", origin_arg, task.to_str().expect("the task path is UTF-8")]);
  git_ok(&task, &["switch", "-q", "-c", TASK_BRANCH]);
  inherit(&task);
  git_ok(&task, &["push", "-q", "-u", "origin", TASK_BRANCH]);

  let work = root.join("continuation");
  git_ok(&repo, &["fetch", "-q", "origin", TASK_BRANCH]);
  git_ok(
    &repo,
    &[
      "worktree",
      "add",
      "-q",
      "-b",
      CONTINUATION_BRANCH,
      work.to_str().expect("UTF-8"),
      &format!("origin/{TASK_BRANCH}"),
    ],
  );
  git_ok(&work, &["config", "user.name", "Synthetic"]);
  git_ok(&work, &["config", "user.email", "synthetic@example.test"]);
  commit(&work, "continuation.txt", "the continuation's own commit\n");
  git_ok(&work, &["push", "-q", "-u", "origin", CONTINUATION_BRANCH]);

  write_session_records(root, session_id, &repo, &work, CONTINUATION_BRANCH, TASK_BRANCH, "origin/main");
  (root.to_path_buf(), work)
}

/// A continuation whose main has not moved lands the inherited commit with its own. The inherited commit is part of the
/// work the continuation delivers, so `land_in` queues both and the landing writes both to main.
#[tokio::test]
#[ignore = "integration"]
async fn a_continuation_from_a_task_branch_lands_inherited_commits_when_main_did_not_move() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, work) = continuation_while_main_is_unmoved(root.path(), SESSION_CONTINUATION_STILL_MAIN, |task| {
    commit(task, "task-extra.txt", "the task branch's extra commit\n");
  })
  .await;
  let mut ctx = TaskLanding::load(&home, SESSION_CONTINUATION_STILL_MAIN, &test_config(&home))
    .await
    .expect("the task session loads");
  let (owner, _) = stub_owner(&home, &work, SESSION_CONTINUATION_STILL_MAIN);
  ctx.queue_program = owner.program.clone();
  let remote = QueueRemote::new(&task_clone(root.path(), "outside"));
  // The branch holds two commits past main, so the landing squashes them under the title and body it names.
  let options = LandOptions {
    title: Some("Continuation".to_string()),
    body: Some("Evidence.".to_string()),
    ..LandOptions::default()
  };

  let waiting = land_in(&ctx, &RuntimeHooks::new(), &home, &options, &remote)
    .await
    .expect("land_in judges the continuation and queues it");
  assert_eq!(waiting.state, STATE_WAITING);
  let end = queued_landing(&ctx, &RuntimeHooks::new(), &home, &waiting.sha, &remote, CADENCE).await;
  let record = landed_record(end, "the continuation lands");
  assert_eq!(record.state, STATE_LANDED_NO_CI);

  let repo = root.path().join("repo");
  fetch_main(&repo).await;
  let files = git_async(&repo, &["ls-tree", "-r", "--name-only", "origin/main"]).await.expect("main's tree reads");
  let files: Vec<&str> = files.lines().collect();
  assert!(files.contains(&"continuation.txt"), "main holds the continuation's file: {files:?}");
  assert!(files.contains(&"task-extra.txt"), "main holds the inherited task-branch file: {files:?}");
}

/// An inherited commit that touches a web page triggers the screenshot gate that the task's own commit would. The first
/// call refuses the landing before any write, because only a review run carries the token that a web page landing needs.
#[tokio::test]
#[ignore = "integration"]
async fn an_inherited_web_commit_triggers_the_screenshot_gate() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, _work) = continuation_while_main_is_unmoved(root.path(), SESSION_CONTINUATION_WEB, |task| {
    fs::create_dir_all(task.join("web/templates")).expect("the web directory is created");
    commit(task, "web/templates/inherited.html", "<p>inherited</p>\n");
  })
  .await;
  let ctx =
    TaskLanding::load(&home, SESSION_CONTINUATION_WEB, &test_config(&home)).await.expect("the task session loads");
  let remote = QueueRemote::new(&task_clone(root.path(), "outside"));

  let error = land_in(&ctx, &RuntimeHooks::new(), &home, &LandOptions::default(), &remote)
    .await
    .expect_err("an inherited web page change is refused without a review run's token");
  assert!(format!("{error:#}").contains("carries no token"), "{error:#}");
}

/// The queued landing of a head that `change` makes unreadable for the required checks: nothing reaches main, the
/// record is `landing-error` with its cause, and no check run is read. Returns that record.
async fn refused_before_its_write(root: &Path, session_id: &str, change: impl FnOnce(&Path)) -> LandingRecord {
  let (home, _work, sha) = queued_task_changed(root, session_id, change).await;
  let ctx = TaskLanding::load(&home, session_id, &test_config(&home)).await.expect("the task session loads");
  let outside = task_clone(root, "outside");
  let main_before = git_async(&outside, &["ls-remote", "origin", "refs/heads/main"]).await.expect("main reads");
  let remote = QueueRemote::new(&outside);
  let end = queued_landing(&ctx, &RuntimeHooks::new(), &home, &sha, &remote, CADENCE).await;
  let record = landed_record(end, "the queued landing");
  assert_eq!(record.state, STATE_LANDING_ERROR, "the refusal is a landing error");
  assert_eq!(record.pushed_at, None, "nothing reached main");
  let main_after = git_async(&outside, &["ls-remote", "origin", "refs/heads/main"]).await.expect("main reads");
  assert_eq!(main_after, main_before, "main is untouched");
  assert_eq!(remote.reads_of(&sha), 0, "no check run is read");
  let stored = read_landing_record(&ctx.session_dir).expect("the record reads").expect("the record is written");
  assert_eq!(stored.state, STATE_LANDING_ERROR, "the stored record is not waiting");
  assert!(scratch_worktrees(&home).is_empty(), "the scratch worktree is removed: {:?}", scratch_worktrees(&home));
  record
}

#[tokio::test]
#[ignore = "integration"]
async fn a_head_whose_workflow_does_not_parse_is_refused_before_its_write_to_main() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let record = refused_before_its_write(root.path(), SESSION_BAD_WORKFLOW, |work| {
    fs::write(work.join(".github/workflows/ci.yml"), "jobs: [\n").expect("the workflow is written");
    git_ok(work, &["add", "."]);
    git_ok(
      work,
      &["-c", "user.name=Synthetic", "-c", "user.email=synthetic@example.test", "commit", "-q", "--amend", "--no-edit"],
    );
  })
  .await;
  let cause = record.error.unwrap_or_default();
  assert!(cause.contains("is not valid YAML"), "the record names the unparseable workflow: {cause}");
}

const SESSION_INTEGRATION_INHERITED: &str = "00000000-0000-4000-8000-000000000034";
const SESSION_INTEGRATION_NEW: &str = "00000000-0000-4000-8000-000000000035";

/// Amends a task's one commit with the workflow `file` and the required list `required`.
fn amend_head_workflow(work: &Path, file: &str, workflow: &str, required: &str) {
  fs::write(work.join(".github/workflows").join(file), workflow).expect("the workflow is written");
  fs::write(work.join("dev/required-checks.txt"), required).expect("the required list is written");
  git_ok(work, &["add", "."]);
  git_ok(
    work,
    &["-c", "user.name=Synthetic", "-c", "user.email=synthetic@example.test", "commit", "-q", "--amend", "--no-edit"],
  );
}

/// Adds the Integration jobs to a task's head on both landing events, in their own workflow, and in the required list
/// the head carries. `gated_repo`'s CI declares neither. The workflow declares the jobs the real one does: the shard
/// and split jobs the required aggregates `need`, so the gate's dependency recovery sees the same closure, and
/// `nightly-report`, a job no required check needs.
fn add_integration_job(work: &Path) {
  amend_head_workflow(
    work,
    "integration.yml",
    "on:\n  pull_request:\n  push:\n    branches:\n      - main\njobs:\n  \
     rust-integration-shard: {}\n  rust-integration:\n    needs: rust-integration-shard\n  \
     node-integration-selected: {}\n  node-integration-support: {}\n  node-integration:\n    \
     needs: [node-integration-selected, node-integration-support]\n  nightly-report: {}\n",
    "rust-test\nLint\nrust-integration\nnode-integration\n",
  );
}

/// Adds a check that runs only on pull requests to a task's head: `key-file-growth`, the job of a workflow whose trigger
/// is `pull_request`, in the required list the head carries. The base has no run of it.
fn add_pull_request_only_check(work: &Path) {
  amend_head_workflow(
    work,
    "key.yml",
    "on:\n  pull_request:\njobs:\n  key-file-growth: {}\n",
    "rust-test\nLint\nkey-file-growth\n",
  );
}

/// The runs of every required check of `add_pull_request_only_check`'s head: the synthetic checks green, and
/// `key-file-growth` on its pull request, green unless `set` names its run.
fn pull_request_only_runs(set: &[ObservedRun]) -> Vec<ObservedRun> {
  let mut runs = synthetic_runs(&[]);
  let run = set
    .iter()
    .find(|run| run.name == "key-file-growth")
    .cloned()
    .unwrap_or_else(|| synthetic_run("key-file-growth", "pull_request", Some("success")));
  runs.push(run);
  runs
}

/// A queued task whose head carries the Integration job.
async fn integration_task(root: &Path, session_id: &str) -> (PathBuf, String) {
  let (home, _work, sha) = queued_task_changed(root, session_id, add_integration_job).await;
  (home, sha)
}

/// The runs of every required check of an integration head: the synthetic checks green, and both Integration jobs on
/// both landing events, each green unless `set` names its run.
fn integration_runs(set: &[ObservedRun]) -> Vec<ObservedRun> {
  let mut runs = synthetic_runs(&[]);
  for check in ["rust-integration", "node-integration"] {
    for event in SYNTHETIC_EVENTS {
      let run = set
        .iter()
        .find(|run| run.name == check && run.event.as_deref() == Some(event))
        .cloned()
        .unwrap_or_else(|| synthetic_run(check, event, Some("success")));
      runs.push(run);
    }
  }
  runs
}

/// `integration_runs` with `extra` runs appended: the dependency jobs' runs that the aggregates' `needs` makes the
/// gate watch. `set` replaces required checks' runs as `integration_runs` does.
fn integration_with(set: &[ObservedRun], extra: &[ObservedRun]) -> Vec<ObservedRun> {
  let mut runs = integration_runs(set);
  runs.extend(extra.iter().cloned());
  runs
}

/// The Integration check fails the same test on the head and on its parent: the failure is inherited, the head lands, and
/// no failure is new.
#[tokio::test]
#[ignore = "integration"]
async fn an_integration_failure_the_parent_also_had_is_inherited() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, sha) = integration_task(root.path(), SESSION_INTEGRATION_INHERITED).await;
  let ctx =
    TaskLanding::load(&home, SESSION_INTEGRATION_INHERITED, &test_config(&home)).await.expect("the task session loads");
  let outside = task_clone(root.path(), "outside");
  let base = git_async(&outside, &["rev-parse", "origin/main"]).await.expect("the parent reads");
  let remote = QueueRemote::new(&outside);
  let failing = red("rust-integration", "push");
  remote.fails(&base, &failing, &["land::tests::breaks"]);
  remote.script(&base, vec![integration_runs(std::slice::from_ref(&failing))]);
  remote.fails(&sha, &failing, &["land::tests::breaks"]);
  remote.script(&sha, vec![integration_runs(std::slice::from_ref(&failing))]);

  let record = land_scripted(&home, &ctx, &sha, &remote).await;

  assert_eq!(record.state, STATE_LANDED, "the same test failed on the parent");
  assert!(
    record.checks.iter().any(|row| row.name == "rust-integration" && row.conclusion.as_deref() == Some("failure"))
  );
  assert!(new_failure_names(&remote, &ctx, &record).await.is_empty());
  assert_eq!(main_tip(&outside).await, sha, "the head is main's tip");
}

/// The Integration check fails only on the head: the failure is new, and the landing ends `ci-failed` naming it.
#[tokio::test]
#[ignore = "integration"]
async fn an_integration_failure_only_the_head_has_is_new() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, sha) = integration_task(root.path(), SESSION_INTEGRATION_NEW).await;
  let ctx =
    TaskLanding::load(&home, SESSION_INTEGRATION_NEW, &test_config(&home)).await.expect("the task session loads");
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let failing = red("rust-integration", "push");
  remote.fails(&sha, &failing, &["land::tests::breaks"]);
  remote.script(&sha, vec![integration_runs(std::slice::from_ref(&failing))]);

  let record = land_scripted(&home, &ctx, &sha, &remote).await;

  assert_eq!(record.state, STATE_CI_FAILED);
  assert_eq!(
    new_failure_names(&remote, &ctx, &record).await,
    vec![named("rust-integration", Some("land::tests::breaks"))]
  );
}

const SESSION_PULL_REQUEST_ONLY_RED: &str = "00000000-0000-4000-8000-000000000037";
const SESSION_PULL_REQUEST_ONLY_NAMED: &str = "00000000-0000-4000-8000-000000000038";

/// PR #6697 merged as e45c6a628e while its head's `key-file-growth` check had concluded red. That check runs only on pull
/// requests, so the base has no run of it, and the failure counts as new: the landing ends `ci-failed` naming it, and the
/// delivery check refuses the delivery. The write is not blocked: the commit is on main, and its red CI refuses the
/// delivery, as it does for every `ci-failed` landing.
#[tokio::test]
#[ignore = "integration"]
async fn a_red_pull_request_only_check_with_no_base_run_counts_as_new_and_refuses_the_landing() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, _work, sha) =
    queued_task_changed(root.path(), SESSION_PULL_REQUEST_ONLY_RED, add_pull_request_only_check).await;
  let ctx =
    TaskLanding::load(&home, SESSION_PULL_REQUEST_ONLY_RED, &test_config(&home)).await.expect("the task session loads");
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let red = synthetic_run("key-file-growth", "pull_request", Some("failure"));
  remote.script(&sha, vec![pull_request_only_runs(std::slice::from_ref(&red))]);

  let record = land_scripted(&home, &ctx, &sha, &remote).await;

  assert_eq!(record.state, STATE_CI_FAILED, "the red check counts against the head");
  assert_eq!(new_failure_names(&remote, &ctx, &record).await, vec![named("key-file-growth", None)]);
  let delivery = delivery::check(&remote, Some(&ctx), &ctx.repo_path, &ctx.base_branch, Some(&record), &sha)
    .await
    .expect("the delivery check reads");
  let delivery::Delivery::Refused { reason } = delivery else {
    panic!("a new red check refuses the delivery");
  };
  assert!(reason.contains("key-file-growth"), "the refusal names the check: {reason}");
}

const SESSION_PR_GATE_REFUSED: &str = "00000000-0000-4000-8000-000000000050";
const SESSION_PR_GATE_INHERITED: &str = "00000000-0000-4000-8000-000000000051";
const SESSION_PR_GATE_BOUND: &str = "00000000-0000-4000-8000-000000000052";

/// A check that runs on push and on pull_request: main's push runs of it judge the head's pull_request failures.
fn add_push_and_pull_request_check(work: &Path) {
  amend_head_workflow(
    work,
    "key.yml",
    "on:\n  push:\n  pull_request:\njobs:\n  key-file-growth: {}\n",
    "rust-test\nLint\nkey-file-growth\n",
  );
}

/// `charliebot land queue acquire` on a pull request runs the head's gate: a failure that main's latest run lacks is
/// refused before anything is queued, so the merge is not sent.
#[tokio::test]
#[ignore = "integration"]
async fn a_pr_head_failure_main_lacks_is_refused_by_the_pr_merge_gate() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, work, sha) =
    queued_task_changed(root.path(), SESSION_PR_GATE_REFUSED, add_push_and_pull_request_check).await;
  let ctx =
    TaskLanding::load(&home, SESSION_PR_GATE_REFUSED, &test_config(&home)).await.expect("the task session loads");
  let base = main_tip(&work).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let mut green_main = synthetic_runs(&[]);
  green_main.push(synthetic_run("key-file-growth", "push", Some("success")));
  remote.script(&base, vec![green_main]);
  let red = synthetic_run("key-file-growth", "pull_request", Some("failure"));
  remote.fails(&sha, &red, &["key_file_growth::grows"]);
  remote.script(&sha, vec![pull_request_only_runs(std::slice::from_ref(&red))]);

  let since = now_rfc3339();
  let watch = main_verdict::Watch { since: &since, cadence: CADENCE, limit_secs: 600 };
  let gate = head_gate::await_head(&remote, &ctx, &sha, watch).await.expect("the gate reads the head");

  let head_gate::HeadGate::Refused { new, .. } = gate else { panic!("a failure main lacks refuses the head") };
  let names: Vec<(String, Option<String>)> = new.into_iter().map(|failure| (failure.check, failure.test)).collect();
  assert_eq!(names, vec![named("key-file-growth", Some("key_file_growth::grows"))]);
}

/// The head fails the test that main's latest run fails, under another temporary path: the path is volatile text, so
/// the failure is inherited and `charliebot land queue acquire` accepts the head.
#[tokio::test]
#[ignore = "integration"]
async fn a_pr_head_failure_main_also_has_under_another_temporary_path_is_inherited() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, work, sha) =
    queued_task_changed(root.path(), SESSION_PR_GATE_INHERITED, add_push_and_pull_request_check).await;
  let ctx =
    TaskLanding::load(&home, SESSION_PR_GATE_INHERITED, &test_config(&home)).await.expect("the task session loads");
  let base = main_tip(&work).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  // The junit parser makes one test id per normalized detail of a failure text; the fake's ids come the same way.
  let failure = |text: &str| -> Vec<TestId> {
    super::failure_key::failure_details(text, "")
      .into_iter()
      .map(|detail| TestId {
        binary: "synthetic::suite".to_string(),
        name: "key_file_growth::grows".to_string(),
        detail,
      })
      .collect()
  };
  let on_main = synthetic_run("key-file-growth", "push", Some("failure"));
  remote
    .failing
    .lock()
    .expect("the failing lock")
    .insert(scoped_url(&base, &on_main), failure("grew in /tmp/aa11bb22/grow.rs:3"));
  let mut main_runs = synthetic_runs(&[]);
  main_runs.push(on_main);
  remote.script(&base, vec![main_runs]);
  let on_head = synthetic_run("key-file-growth", "pull_request", Some("failure"));
  remote
    .failing
    .lock()
    .expect("the failing lock")
    .insert(scoped_url(&sha, &on_head), failure("grew in /tmp/cc33dd44/grow.rs:3"));
  remote.script(&sha, vec![pull_request_only_runs(std::slice::from_ref(&on_head))]);

  let since = now_rfc3339();
  let watch = main_verdict::Watch { since: &since, cadence: CADENCE, limit_secs: 600 };
  let gate = head_gate::await_head(&remote, &ctx, &sha, watch).await.expect("the gate reads the head");

  let head_gate::HeadGate::Clear { repairs } = gate else { panic!("an inherited failure clears the head") };
  assert!(!repairs, "the head fails what main fails, so it repairs nothing");
}

/// A check still running when the call's bound passes ends the gate unsettled: the result names the check and nothing
/// is queued.
#[tokio::test]
#[ignore = "integration"]
async fn a_pr_head_check_still_running_at_the_bound_is_named_unsettled() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, _work, sha) =
    queued_task_changed(root.path(), SESSION_PR_GATE_BOUND, add_push_and_pull_request_check).await;
  let ctx = TaskLanding::load(&home, SESSION_PR_GATE_BOUND, &test_config(&home)).await.expect("the task session loads");
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let running = synthetic_run("key-file-growth", "pull_request", None);
  remote.script(&sha, vec![pull_request_only_runs(std::slice::from_ref(&running))]);

  let watch = main_verdict::Watch { since: "2000-01-01T00:00:00Z", cadence: CADENCE, limit_secs: 60 };
  let gate = head_gate::await_head(&remote, &ctx, &sha, watch).await.expect("the gate reads the head");

  let head_gate::HeadGate::Unsettled { not_started, named, .. } = gate else {
    panic!("a check still running at the bound is unsettled")
  };
  assert!(!not_started, "the check started, so it is not a check that never registered");
  assert!(named.contains("key-file-growth (pull_request)"), "the result names the check: {named}");
  assert!(named.contains("60 s"), "the result names the bound: {named}");
}

/// A failure that names a test is not inherited when the base has no run of its check: the base cannot hold the test
/// under that check, so the failure is new and it is named with its test.
#[tokio::test]
#[ignore = "integration"]
async fn a_named_failure_of_a_check_with_no_base_run_is_new_not_inherited() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, _work, sha) =
    queued_task_changed(root.path(), SESSION_PULL_REQUEST_ONLY_NAMED, add_pull_request_only_check).await;
  let ctx = TaskLanding::load(&home, SESSION_PULL_REQUEST_ONLY_NAMED, &test_config(&home))
    .await
    .expect("the task session loads");
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let red = synthetic_run("key-file-growth", "pull_request", Some("failure"));
  remote.fails(&sha, &red, &["key_file_growth::grows"]);
  remote.script(&sha, vec![pull_request_only_runs(std::slice::from_ref(&red))]);

  let record = land_scripted(&home, &ctx, &sha, &remote).await;

  assert_eq!(record.state, STATE_CI_FAILED, "the named failure counts against the head");
  assert_eq!(
    new_failure_names(&remote, &ctx, &record).await,
    vec![named("key-file-growth", Some("key_file_growth::grows"))]
  );
}

const SESSION_PULL_REQUEST_ONLY_LATER: &str = "00000000-0000-4000-8000-000000000039";

/// A pull-request-only check that is red on the head has no run on the head's parent. A later main commit whose own
/// pull-request run of the check passes ran it on another diff, so that green run does not clear the head's failure: the
/// failure counts as new.
#[tokio::test]
#[ignore = "integration"]
async fn a_pull_request_only_red_is_not_cleared_by_a_later_main_commit_that_passes_its_own_run() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, _work, sha) =
    queued_task_changed(root.path(), SESSION_PULL_REQUEST_ONLY_LATER, add_pull_request_only_check).await;
  let ctx = TaskLanding::load(&home, SESSION_PULL_REQUEST_ONLY_LATER, &test_config(&home))
    .await
    .expect("the task session loads");
  let outside = task_clone(root.path(), "outside");
  let base = git_async(&outside, &["rev-parse", "origin/main"]).await.expect("the parent reads");
  let remote = QueueRemote::new(&outside);
  let red = synthetic_run("key-file-growth", "pull_request", Some("failure"));
  remote.script(&sha, vec![pull_request_only_runs(std::slice::from_ref(&red))]);
  let later = advance_main(&outside).await;
  remote.script(&later, vec![pull_request_only_runs(&[])]);
  let written = LandingRecord { pushed_at: Some(now_rfc3339()), base_before: Some(base), ..queue_record(701, &sha) };

  let record = post_merge::observe(&remote, &ctx, written, CADENCE).await.expect("the head observes");

  assert_eq!(record.state, STATE_CI_FAILED, "the later commit's run of another diff does not clear the head's red");
  assert_eq!(new_failure_names(&remote, &ctx, &record).await, vec![named("key-file-growth", None)]);
}

/// A write that reached main whose observation then fails ends in a `landing-error` record that names the cause: main
/// holds the commit, and the record does not stay `waiting`.
#[tokio::test]
#[ignore = "integration"]
async fn a_failed_observation_after_the_write_ends_in_a_landing_error_that_names_its_cause() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, _work, sha) = queued_task(root.path(), SESSION_OBSERVE_FAILS).await;
  let ctx = TaskLanding::load(&home, SESSION_OBSERVE_FAILS, &test_config(&home)).await.expect("the task session loads");
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  remote.fail_observation("GitHub refused the check-run read");

  let end = queued_landing(&ctx, &RuntimeHooks::new(), &home, &sha, &remote, CADENCE).await;

  let record = landed_record(end, "the queued landing");
  assert_eq!(record.state, STATE_LANDING_ERROR);
  assert!(record.pushed_at.is_some(), "the commit reached main before its observation failed");
  let cause = record.error.clone().unwrap_or_default();
  assert!(cause.contains("GitHub refused the check-run read"), "the record names the cause: {cause}");
  let main = git_async(&outside, &["ls-remote", "origin", "refs/heads/main"]).await.expect("main reads");
  assert_eq!(main.split_whitespace().next(), Some(record.sha.as_str()), "main holds the commit");
  let stored = read_landing_record(&ctx.session_dir).expect("the record reads").expect("the record is written");
  assert_eq!(stored.state, STATE_LANDING_ERROR, "the stored record is not waiting");
  assert!(scratch_worktrees(&home).is_empty(), "the scratch worktree is removed: {:?}", scratch_worktrees(&home));
}

/// A queued command whose head main moved past writes the rebased commit, so its record names that commit, not the queued
/// head. When the observation of the written commit fails, the record that the session holds ends in `landing-error`
/// with the cause. A verdict written under the queued head would be refused, and the record would stay `waiting`.
#[tokio::test]
#[ignore = "integration"]
async fn a_failed_observation_of_a_rebased_write_ends_in_a_stored_landing_error_that_names_its_cause() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, _work, sha) = queued_task(root.path(), SESSION_OBSERVE_MOVED).await;
  let ctx = TaskLanding::load(&home, SESSION_OBSERVE_MOVED, &test_config(&home)).await.expect("the task session loads");
  let outside = task_clone(root.path(), "outside");
  push_main_commit(&outside).await.expect("the other landing moves main");
  let remote = QueueRemote::new(&outside);
  remote.fail_observation("GitHub refused the check-run read");

  let end = queued_landing(&ctx, &RuntimeHooks::new(), &home, &sha, &remote, CADENCE).await;

  let record = landed_record(end, "the queued landing");
  assert_ne!(record.sha, sha, "the write is rebased onto the moved main");
  assert_eq!(record.state, STATE_LANDING_ERROR);
  let cause = record.error.clone().unwrap_or_default();
  assert!(cause.contains("GitHub refused the check-run read"), "the record names the cause: {cause}");
  let stored = read_landing_record(&ctx.session_dir).expect("the record reads").expect("the record is written");
  assert_eq!(stored, record, "landing.json holds the record that the queued landing returned");
  let main = git_async(&outside, &["ls-remote", "origin", "refs/heads/main"]).await.expect("main reads");
  assert_eq!(main.split_whitespace().next(), Some(record.sha.as_str()), "main holds the rebased commit");
  assert!(scratch_worktrees(&home).is_empty(), "the scratch worktree is removed: {:?}", scratch_worktrees(&home));
}

/// A queued command that a stop ends after its write reached main, while the observation is unfinished, leaves a
/// `waiting` record on the written commit. The record becomes `landing-error` naming the stop, and keeps the write's
/// fields.
#[tokio::test]
#[ignore = "integration"]
async fn a_queued_command_stopped_after_its_write_ends_in_a_landing_error_that_names_the_stop() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, _work, sha) = queued_task(root.path(), SESSION_STOPPED_AFTER_WRITE).await;
  let ctx =
    TaskLanding::load(&home, SESSION_STOPPED_AFTER_WRITE, &test_config(&home)).await.expect("the task session loads");
  let written =
    LandingRecord { pushed_at: Some(now_rfc3339()), base_before: Some(sha.clone()), ..queue_record(701, &sha) };
  write_landing_record(&ctx.session_dir, &written).expect("the written record is stored");
  let stop = anyhow::anyhow!("the queued landing of {sha} was stopped by SIGTERM");

  let record = landed_record(post_merge::end_queued(&ctx, &sha, Err(stop)), "the stopped command");

  assert_eq!(record.state, STATE_LANDING_ERROR, "the stop ends the record in a landing error");
  let cause = record.error.clone().unwrap_or_default();
  assert!(cause.contains("stopped by SIGTERM"), "the record names the stop: {cause}");
  assert_eq!(record.pushed_at, written.pushed_at, "the record keeps the write's time");
  assert_eq!(record.base_before, written.base_before, "the record keeps the write's base");
  let stored = read_landing_record(&ctx.session_dir).expect("the record reads").expect("the record is written");
  assert_eq!(stored.state, STATE_LANDING_ERROR, "the stored record is not waiting");
}

/// A queued command that ends in an error before its write keeps that error as its end, and its `waiting` record
/// becomes `landing-error` with the cause, so no record stays `waiting` once the command ends. Nothing reached main,
/// and a later call starts from that record.
#[tokio::test]
#[ignore = "integration"]
async fn a_queued_command_ended_by_an_error_before_its_write_records_the_cause() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, _work, sha) = queued_task(root.path(), SESSION_STOPPED_BEFORE_WRITE).await;
  let ctx =
    TaskLanding::load(&home, SESSION_STOPPED_BEFORE_WRITE, &test_config(&home)).await.expect("the task session loads");
  let failure = anyhow::anyhow!("the required list is unreadable");

  let error = match post_merge::end_queued(&ctx, &sha, Err(failure)) {
    Err(error) => error,
    Ok(_) => panic!("an error before the write ends as an error"),
  };
  assert!(format!("{error:#}").contains("the required list is unreadable"), "the error is kept: {error:#}");
  let stored = read_landing_record(&ctx.session_dir).expect("the record reads").expect("the record is written");
  assert_eq!(stored.state, STATE_LANDING_ERROR, "the record is terminal, not waiting");
  assert_eq!(stored.queue_ref, None, "the record names no queue entry");
  assert!(stored.error.unwrap_or_default().contains("the required list is unreadable"), "the record names the cause");
  assert_eq!(stored.pushed_at, None, "nothing reached main");
}

/// A queued command that fails after it takes its turn releases its own queue entry and its turn, and its record
/// ends in `landing-error` with the cause. The head carries a credential value that the outbound check refuses, so
/// the failure comes after the turn is taken and before anything reaches main.
#[tokio::test]
#[ignore = "integration"]
async fn a_queued_command_that_fails_after_its_turn_removes_its_entry_and_names_the_cause() {
  const SECRET: &str = "fake-queued-error-value-0001";
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, _work, sha) = queued_task_changed(root.path(), SESSION_ERROR_EXIT, |work| {
    commit(work, "leak.txt", &format!("the key is {SECRET}\n"));
  })
  .await;
  fs::write(home.join("credentials.yaml"), format!("planted:\n  api_key: {SECRET}\n"))
    .expect("the credentials file is written");
  let ctx = TaskLanding::load(&home, SESSION_ERROR_EXIT, &test_config(&home)).await.expect("the task session loads");
  let outside = task_clone(root.path(), "outside");
  let site = land_queue::Site::new(outside.clone());
  let owner_key = land_queue::owner_token(SESSION_ERROR_EXIT).expect("the session id names a token");
  let main_before = git_async(&outside, &["ls-remote", "origin", "refs/heads/main"]).await.expect("main reads");
  let mut remote = QueueRemote::new(&outside);
  remote.pr_text = Some(("Credential check".to_string(), "The head carries a planted value.".to_string()));

  let error = match queued_landing(&ctx, &RuntimeHooks::new(), &home, &sha, &remote, CADENCE).await {
    Err(error) => error,
    Ok(_) => panic!("the head's credential value is refused"),
  };
  let text = format!("{error:#}");
  assert!(text.contains("credentials.yaml leaf planted.api_key"), "the cause is kept: {text}");
  assert!(!text.contains(SECRET), "the value never appears: {text}");

  let stored = read_landing_record(&ctx.session_dir).expect("the record reads").expect("the record is written");
  assert_eq!(stored.state, STATE_LANDING_ERROR, "the record ends in a landing error");
  assert_eq!(stored.queue_ref, None, "the record names no queue entry");
  let recorded = stored.error.unwrap_or_default();
  assert!(recorded.contains("credentials.yaml leaf planted.api_key"), "the record names the cause: {recorded}");
  assert_eq!(stored.pushed_at, None, "nothing reached main");
  let view = site.read().await.expect("the queue reads");
  assert!(view.entry_of(701, &owner_key).is_none(), "the failed command removed its queue entry");
  assert!(view.turn.is_none(), "the failed command released the turn");
  let left = git_async(&outside, &["ls-remote", "origin", land_queue::TURN_REF, "refs/land-queue/*"])
    .await
    .expect("ls-remote runs");
  assert!(left.is_empty(), "origin holds no queue refs after the failure: {left}");
  let main_after = git_async(&outside, &["ls-remote", "origin", "refs/heads/main"]).await.expect("main reads");
  assert_eq!(main_after, main_before, "main is untouched");
  assert!(scratch_worktrees(&home).is_empty(), "the scratch worktree is removed: {:?}", scratch_worktrees(&home));
}

/// A stale entry of an earlier run its owner left, ahead of this landing in the queue order, does not block it: its
/// heartbeat is past the dead bound, so this landing's read prunes it, the landing takes the turn and lands, and origin
/// is left with no stale queue ref.
#[tokio::test]
#[ignore = "integration"]
async fn a_stale_entry_ahead_in_the_queue_does_not_block_a_later_landing() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, work, sha) = queued_task(root.path(), SESSION_STALE_AHEAD).await;
  let ctx = TaskLanding::load(&home, SESSION_STALE_AHEAD, &test_config(&home)).await.expect("the task session loads");
  let session_e = land_queue::owner_token(SESSION_E).expect("the session id names a token");
  let stale_ref = land_queue::EntryName::new(1_795_000_000_000, 7, &session_e).refname();
  push_stale_beat(&root.path().join("repo"), &main_tip(&work).await, &stale_ref, 600);
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);

  let record = land_scripted(&home, &ctx, &sha, &remote).await;
  assert_eq!(record.state, STATE_LANDED, "the stale entry does not block the landing");
  let left = git_async(&outside, &["ls-remote", "origin", land_queue::TURN_REF, "refs/land-queue/*"])
    .await
    .expect("ls-remote runs");
  assert!(left.is_empty(), "origin holds no stale queue ref after the landing: {left}");
}

/// Task completion can remove the session's worktree while its landing waits. The queued landing reads the task record
/// and the repository only, so it still publishes.
#[tokio::test]
#[ignore = "integration"]
async fn a_queued_landing_completes_after_its_session_worktree_is_removed() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, work, sha) = queued_task(root.path(), SESSION_WORKTREE_GONE).await;
  fs::remove_dir_all(&work).expect("the session worktree is removed");
  let ctx = TaskLanding::load(&home, SESSION_WORKTREE_GONE, &test_config(&home))
    .await
    .expect("the task loads without its worktree");
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let end = queued_landing(&ctx, &RuntimeHooks::new(), &home, &sha, &remote, CADENCE).await;
  let record = landed_record(end, "the queued landing");
  assert_eq!(record.state, STATE_LANDED);
  let main = git_async(&outside, &["ls-remote", "origin", "refs/heads/main"]).await.expect("main reads");
  assert_eq!(main.split_whitespace().next(), Some(record.sha.as_str()), "the landed commit is main's tip");
  assert!(scratch_worktrees(&home).is_empty(), "the scratch worktree is removed: {:?}", scratch_worktrees(&home));
}

/// The child process of `a_stop_signal_ends_a_queued_landing_and_removes_its_scratch_worktree`: runs one queued
/// landing over the paths the environment names and writes how it ended to the result file. Without that
/// environment the test does nothing, so only the parent starts it.
#[tokio::test]
#[ignore = "integration"]
async fn queued_landing_child() {
  let Some(home) = std::env::var_os(CHILD_HOME_ENV) else {
    return;
  };
  let home = PathBuf::from(home);
  let sha = std::env::var(CHILD_SHA_ENV).expect("the child receives the queued sha");
  let remote_work = PathBuf::from(std::env::var_os(CHILD_REMOTE_ENV).expect("the child receives the remote's clone"));
  let result = PathBuf::from(std::env::var_os(CHILD_RESULT_ENV).expect("the child receives its result file"));
  let mut ctx = TaskLanding::load(&home, SESSION_SIGNAL, &test_config(&home)).await.expect("the task session loads");
  if std::env::var_os(CHILD_ORIGIN_GITHUB_ENV).is_some() {
    ctx.origin_on_github = true;
    // The synthetic origin is no GitHub URL, so the venue read left the CharlieBot repository unset. A GitHub venue
    // reads the checkout that `CHARLIEBOT_REPO_ROOT` names, so the child reads it as well.
    ctx.charliebot_repo = super::shared::charliebot_repo().await.expect("the child's checkout has an origin");
    ctx.status_api = std::env::var(CHILD_STATUS_API_ENV).expect("the child receives the status API base");
  }
  let mut remote = QueueRemote::new(&remote_work);
  remote.ci_pending = std::env::var_os(CHILD_CI_PENDING_ENV).is_some();
  if remote.ci_pending {
    let tip = git_async(&remote_work, &["ls-remote", "origin", "refs/heads/main"]).await.expect("main reads");
    let tip = tip.split_whitespace().next().expect("main has a tip").to_string();
    remote.script(&sha, vec![synthetic_runs(&[])]);
    remote.script(&tip, vec![synthetic_runs(&[])]);
  }
  let outcome = match queued_landing(&ctx, &RuntimeHooks::new(), &home, &sha, &remote, CADENCE).await {
    Ok(QueueEnd::Record(record)) => format!("record {}", record.state),
    Ok(QueueEnd::Superseded) => "superseded".to_string(),
    Err(error) => format!("error: {error:#}"),
  };
  fs::write(&result, outcome).expect("the child writes its outcome");
}

/// Runs the queued landing of `sha` in a child process whose origin is GitHub, under `home`. `checkout` is the CharlieBot
/// checkout that the child's status route names through `CHARLIEBOT_REPO_ROOT`, and `status_api` is the GitHub API base
/// that its status write posts to. Returns how the landing ended and what the child printed on stderr.
fn github_landing_child(
  home: &Path,
  sha: &str,
  remote: &Path,
  result: &Path,
  checkout: &Path,
  status_api: &str,
) -> (String, String) {
  let output = Command::new(std::env::current_exe().expect("the test binary path reads"))
    .args(["land::synthetic_repo_tests::queued_landing_child", "--exact", "--ignored", "--nocapture"])
    .env(CHILD_HOME_ENV, home)
    .env(CHILD_SHA_ENV, sha)
    .env(CHILD_REMOTE_ENV, remote)
    .env(CHILD_RESULT_ENV, result)
    .env(CHILD_ORIGIN_GITHUB_ENV, "1")
    .env(CHILD_STATUS_API_ENV, status_api)
    .env(REPO_ROOT_ENV, checkout)
    .output()
    .expect("the child starts");
  assert!(output.status.success(), "the child exits: {}", String::from_utf8_lossy(&output.stderr));
  let outcome = fs::read_to_string(result).expect("the child wrote its outcome");
  (outcome, String::from_utf8_lossy(&output.stderr).into_owned())
}

/// The origin URL that the queued task's clones fetch from: the synthetic origin under `root`.
fn synthetic_origin_url(root: &Path) -> String {
  format!("file://{}", root.join("origin.git").display())
}

/// A checkout under `root` whose origin is `origin_url`: the CharlieBot checkout that a child's status route names.
fn checkout_with_origin(root: &Path, origin_url: &str) -> PathBuf {
  let checkout = root.join("charlie-checkout");
  fs::create_dir_all(&checkout).expect("the checkout directory is created");
  git_ok(&checkout, &["init", "-q"]);
  git_ok(&checkout, &["remote", "add", "origin", origin_url]);
  checkout
}

/// Writes `home`'s config with an App token command that prints a token and exits 0, so a status write under it
/// reaches the GitHub API base without a real credential.
fn write_app_token_config(home: &Path, root: &Path) {
  let command = root.join("app-token");
  write_executable(&command, "#!/bin/sh\nprintf 'synthetic-token\\n'\n");
  fs::write(home.join("config.yaml"), format!("github:\n  app_token_command: {}\n", command.display()))
    .expect("the config is written");
}

/// A stand-in GitHub API that answers every request with 403 and counts the requests it reads, the way GitHub refuses a
/// commit status that the App may not write. The listener thread serves for the rest of the test process.
fn refusing_status_endpoint() -> (String, Arc<AtomicUsize>) {
  use std::io::Write;
  let body = r#"{"message":"Resource not accessible by integration"}"#;
  let answer = format!(
    "HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
    body.len()
  );
  let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a loopback port is free");
  let base = format!("http://{}/", listener.local_addr().expect("the listener has an address"));
  let requests = Arc::new(AtomicUsize::new(0));
  let counted = requests.clone();
  std::thread::spawn(move || {
    for stream in listener.incoming() {
      let mut stream = stream.expect("the connection arrives");
      read_request(&mut stream);
      counted.fetch_add(1, Ordering::SeqCst);
      stream.write_all(answer.as_bytes()).expect("the answer writes");
    }
  });
  (base, requests)
}

/// Reads one request's head and the body that its `Content-Length` declares, so the connection closes with nothing
/// unread. A request that declares no length has no body.
fn read_request(stream: &mut std::net::TcpStream) {
  use std::io::Read;
  let mut buf = Vec::new();
  let head_end = loop {
    if let Some(at) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
      break at + 4;
    }
    let mut chunk = [0u8; 1024];
    let read = stream.read(&mut chunk).expect("the request head reads");
    assert!(read > 0, "the request ends inside its head");
    buf.extend_from_slice(&chunk[..read]);
  };
  let head = String::from_utf8_lossy(&buf[..head_end]).to_ascii_lowercase();
  let length = head
    .lines()
    .find_map(|line| line.strip_prefix("content-length:"))
    .map_or(0, |value| value.trim().parse::<usize>().expect("the content length is a number"));
  while buf.len() < head_end + length {
    let mut chunk = [0u8; 1024];
    let read = stream.read(&mut chunk).expect("the request body reads");
    assert!(read > 0, "the request ends inside its body");
    buf.extend_from_slice(&chunk[..read]);
  }
}

/// A landing on a repository that the gh gate does not read writes no status, even though the host sets the App token
/// command and GitHub would refuse the write: the landing moves main and records itself landed.
#[tokio::test]
#[ignore = "integration"]
async fn a_landing_on_a_repository_no_gate_reads_writes_no_status() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, _, sha) = queued_task(root.path(), SESSION_SIGNAL).await;
  write_app_token_config(&home, root.path());
  let remote = task_clone(root.path(), "outside");
  let checkout = checkout_with_origin(root.path(), "https://github.com/synthetic-owner/charlie-bot.git");
  let (status_api, status_requests) = refusing_status_endpoint();
  let main_before = origin_main(&remote);

  let (outcome, stderr) =
    github_landing_child(&home, &sha, &remote, &root.path().join("result.txt"), &checkout, &status_api);

  assert_eq!(outcome, format!("record {STATE_LANDED}"), "stderr: {stderr}");
  assert_eq!(status_requests.load(Ordering::SeqCst), 0, "the landing wrote a status to a repository no gate reads");
  assert_ne!(origin_main(&remote), main_before, "the landing moves main");
  assert!(stderr.lines().any(|line| line.contains(&sha)), "the landing prints the one line that says so: {stderr}");
}

/// A landing on the repository that the gh gate reads writes the status with the App token command, and a refusal
/// there still stops the landing: it records landing-error and leaves main where it was.
#[tokio::test]
#[ignore = "integration"]
async fn a_landing_on_the_status_reader_stops_when_the_status_is_refused() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, _, sha) = queued_task(root.path(), SESSION_SIGNAL).await;
  write_app_token_config(&home, root.path());
  let remote = task_clone(root.path(), "outside");
  let checkout = checkout_with_origin(root.path(), &synthetic_origin_url(root.path()));
  let (status_api, status_requests) = refusing_status_endpoint();
  let main_before = origin_main(&remote);

  let (_, stderr) = github_landing_child(&home, &sha, &remote, &root.path().join("result.txt"), &checkout, &status_api);

  assert_eq!(status_requests.load(Ordering::SeqCst), 1, "the landing posts its status once: {stderr}");
  let ctx = TaskLanding::load(&home, SESSION_SIGNAL, &test_config(&home)).await.expect("the task session loads");
  let record = read_landing_record(&ctx.session_dir).expect("the record reads").expect("the record is written");
  assert_eq!(record.state, STATE_LANDING_ERROR);
  assert_eq!(origin_main(&remote), main_before, "a refused status leaves main where it was");
}

/// The landing on the status reader's repository prints the status line when the host sets no App token command. When
/// the host sets one, the route takes the write instead: a command that does not exist fails that write here, and the
/// line is absent.
#[tokio::test]
#[ignore = "integration"]
async fn a_github_landing_prints_the_status_line_only_without_the_app_token_command() {
  // No write reaches this endpoint: the unset route prints the line, and the missing command fails before the POST.
  let unreached_api = "http://127.0.0.1:1/";
  let unset_root = tempfile::tempdir().expect("temporary directory is available");
  let (unset_home, _, unset_sha) = queued_task(unset_root.path(), SESSION_SIGNAL).await;
  let unset_remote = task_clone(unset_root.path(), "outside");
  let unset_checkout = checkout_with_origin(unset_root.path(), &synthetic_origin_url(unset_root.path()));
  let (unset_outcome, unset_stderr) = github_landing_child(
    &unset_home,
    &unset_sha,
    &unset_remote,
    &unset_root.path().join("result.txt"),
    &unset_checkout,
    unreached_api,
  );
  assert!(unset_outcome.starts_with("record "), "the unset landing ends with a record: {unset_outcome}");
  let line = status_post::unset_line(&unset_sha);
  assert!(unset_stderr.lines().any(|printed| printed == line), "the unset landing prints the line: {unset_stderr}");

  let set_root = tempfile::tempdir().expect("temporary directory is available");
  let (set_home, _, set_sha) = queued_task(set_root.path(), SESSION_SIGNAL).await;
  let missing_command = set_root.path().join("no-such-app-token-command");
  fs::write(set_home.join("config.yaml"), format!("github:\n  app_token_command: {}\n", missing_command.display()))
    .expect("the config is written");
  let set_remote = task_clone(set_root.path(), "outside");
  let set_checkout = checkout_with_origin(set_root.path(), &synthetic_origin_url(set_root.path()));
  let (set_outcome, set_stderr) = github_landing_child(
    &set_home,
    &set_sha,
    &set_remote,
    &set_root.path().join("result.txt"),
    &set_checkout,
    unreached_api,
  );
  assert!(
    set_outcome.starts_with("error:") && set_outcome.contains(&missing_command.display().to_string()),
    "the set landing takes the write, which the missing command fails: {set_outcome}"
  );
  assert!(!set_stderr.contains("was not written"), "the set landing prints no status line: {set_stderr}");
}

#[tokio::test]
#[ignore = "integration"]
async fn a_stop_signal_ends_a_queued_landing_and_removes_its_scratch_worktree() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, work, sha) = queued_task(root.path(), SESSION_SIGNAL).await;
  let holder_work = task_clone(root.path(), "holder");
  let outside = task_clone(root.path(), "outside");
  let holder_site = land_queue::Site::new(holder_work.clone());
  let main_tip = git_async(&holder_work, &["rev-parse", "origin/main"]).await.expect("the main tip reads");
  let mut holder = land_queue::Claim::direct(&holder_site, 700, &main_tip);
  assert_eq!(holder.take_turn().await.expect("the holder takes the turn"), land_queue::Take::Taken);

  // The child waits behind the holder. The signal goes to the child's pid alone: a signal to its group would also stop
  // the git process the child is running, and that failure would end the command before the stop does.
  let result = root.path().join("child-result.txt");
  let mut child = std::process::Command::new(std::env::current_exe().expect("the test binary path reads"))
    .args(["land::synthetic_repo_tests::queued_landing_child", "--exact", "--ignored", "--nocapture"])
    .env(CHILD_HOME_ENV, &home)
    .env(CHILD_SHA_ENV, &sha)
    .env(CHILD_REMOTE_ENV, &outside)
    .env(CHILD_RESULT_ENV, &result)
    .spawn()
    .expect("the child starts");
  let site = land_queue::Site::new(work.clone());
  let owner_key = land_queue::owner_token(SESSION_SIGNAL).expect("the session id names a token");
  tokio::time::timeout(Duration::from_secs(60), async {
    while site.read().await.expect("the queue reads").entry_of(701, &owner_key).is_none() {
      tokio::time::sleep(Duration::from_millis(20)).await;
    }
  })
  .await
  .expect("the child queued within 60 s");
  assert_eq!(scratch_worktrees(&home).len(), 1, "the child's scratch worktree exists while it waits");

  let pid = libc::pid_t::try_from(child.id()).expect("a pid fits pid_t");
  // SAFETY: `pid` is the child's pid, a process this test spawned and has not waited for yet.
  let sent = unsafe { libc::kill(pid, libc::SIGTERM) };
  assert_eq!(sent, 0, "the stop signal is sent to the child");
  let status =
    tokio::task::spawn_blocking(move || child.wait()).await.expect("the wait task ends").expect("the child exits");
  assert!(status.success(), "the child writes its outcome and exits: {status}");
  let outcome = fs::read_to_string(&result).expect("the child wrote its outcome");
  assert!(outcome.contains("stopped by SIGTERM"), "the child ended by the signal: {outcome}");
  assert!(
    scratch_worktrees(&home).is_empty(),
    "the signal removed the scratch worktree: {:?}",
    scratch_worktrees(&home)
  );
  assert_eq!(head(&work), sha, "the session's worktree keeps its head");
  let view = site.read().await.expect("the queue reads");
  assert!(view.entry_of(701, &owner_key).is_none(), "the stop removed the child's queue entry");
  let ctx = TaskLanding::load(&home, SESSION_SIGNAL, &test_config(&home)).await.expect("the task session loads");
  let stored = read_landing_record(&ctx.session_dir).expect("the record reads").expect("the record is written");
  assert_eq!(stored.state, STATE_LANDING_ERROR, "the stop ends the record in a landing error");
  assert_eq!(stored.queue_ref, None, "the record names no queue entry");
  assert!(stored.error.unwrap_or_default().contains("stopped by SIGTERM"), "the record names the stop");
  holder.release().await.expect("the holder releases the turn");
}

/// Installs a post-receive hook on origin that holds the first push reaching it until `gate` exists. Origin updates the
/// pushed refs before that hook runs, so a held push has already left its entry on origin while its client still waits.
/// The hook stops waiting after a minute, so a test that fails before it opens the gate leaves no process behind.
fn hold_first_push_at(origin: &Path, marker: &Path, gate: &Path) {
  use std::os::unix::fs::PermissionsExt as _;
  let script = format!(
    "#!/bin/sh\nif [ -e '{marker}' ]; then exit 0; fi\n: > '{marker}'\ni=0\nwhile [ ! -e '{gate}' ] && [ $i -lt 600 ]; do\n  sleep 0.1\n  i=$((i + 1))\ndone\n",
    marker = marker.display(),
    gate = gate.display(),
  );
  let hook = origin.join("hooks").join("post-receive");
  fs::write(&hook, script).expect("the hook is written");
  fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).expect("the hook is executable");
}

/// A stop that arrives while a queued command's enter waits on origin ends the command and removes the entry that the
/// enter's push already left there. The hook holds that push after origin takes the entry, so the stop reaches the enter
/// before it returns the claim.
#[tokio::test]
#[ignore = "integration"]
async fn a_stop_during_the_enter_removes_the_entry_its_push_left_on_origin() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, work, sha) = queued_task(root.path(), SESSION_SIGNAL).await;
  let outside = task_clone(root.path(), "outside");
  let gate = root.path().join("gate");
  hold_first_push_at(&root.path().join("origin.git"), &root.path().join("held-once"), &gate);

  let result = root.path().join("child-result.txt");
  let mut child = std::process::Command::new(std::env::current_exe().expect("the test binary path reads"))
    .args(["land::synthetic_repo_tests::queued_landing_child", "--exact", "--ignored", "--nocapture"])
    .env(CHILD_HOME_ENV, &home)
    .env(CHILD_SHA_ENV, &sha)
    .env(CHILD_REMOTE_ENV, &outside)
    .env(CHILD_RESULT_ENV, &result)
    .spawn()
    .expect("the child starts");
  let site = land_queue::Site::new(work.clone());
  let owner_key = land_queue::owner_token(SESSION_SIGNAL).expect("the session id names a token");
  tokio::time::timeout(Duration::from_secs(60), async {
    while site.read().await.expect("the queue reads").entry_of(701, &owner_key).is_none() {
      tokio::time::sleep(Duration::from_millis(20)).await;
    }
  })
  .await
  .expect("the child's entry reached origin within 60 s");

  // The entry is on origin, and the push that made it has not returned: the child holds no claim yet.
  let pid = libc::pid_t::try_from(child.id()).expect("a pid fits pid_t");
  // SAFETY: `pid` is the child's pid, a process this test spawned and has not waited for yet.
  let sent = unsafe { libc::kill(pid, libc::SIGTERM) };
  assert_eq!(sent, 0, "the stop signal is sent to the child");
  let status =
    tokio::task::spawn_blocking(move || child.wait()).await.expect("the wait task ends").expect("the child exits");
  // Only now does the held push finish. Opening the gate after the child exits keeps the child's own pushes unheld.
  fs::write(&gate, "").expect("the gate opens");
  assert!(status.success(), "the child writes its outcome and exits: {status}");
  let outcome = fs::read_to_string(&result).expect("the child wrote its outcome");
  assert!(outcome.contains("stopped by SIGTERM"), "the child ended by the signal: {outcome}");
  let view = site.read().await.expect("the queue reads");
  assert!(view.entry_of(701, &owner_key).is_none(), "the stop removed the entry that the enter's push left on origin");
  assert!(scratch_worktrees(&home).is_empty(), "the scratch worktree is removed: {:?}", scratch_worktrees(&home));
}

/// A queued command that a SIGTERM stops while it observes the CI of a commit it rebased and wrote to main ends its record
/// as `landing-error` naming the stop. The record names the written commit, which main holds, and not the queued head.
#[tokio::test]
#[ignore = "integration"]
async fn a_stop_during_the_observation_of_a_rebased_write_ends_in_a_stored_landing_error() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, _work, sha) = queued_task(root.path(), SESSION_SIGNAL).await;
  let outside = task_clone(root.path(), "outside");
  push_main_commit(&outside).await.expect("the other landing moves main");
  let ctx = TaskLanding::load(&home, SESSION_SIGNAL, &test_config(&home)).await.expect("the task session loads");

  // The checks of the commit the child writes never conclude, so its observation runs until the signal stops it.
  let result = root.path().join("child-result.txt");
  let mut child = std::process::Command::new(std::env::current_exe().expect("the test binary path reads"))
    .args(["land::synthetic_repo_tests::queued_landing_child", "--exact", "--ignored", "--nocapture"])
    .env(CHILD_HOME_ENV, &home)
    .env(CHILD_SHA_ENV, &sha)
    .env(CHILD_REMOTE_ENV, &outside)
    .env(CHILD_RESULT_ENV, &result)
    .env(CHILD_CI_PENDING_ENV, "1")
    .spawn()
    .expect("the child starts");
  let written = tokio::time::timeout(Duration::from_secs(60), async {
    loop {
      let stored = read_landing_record(&ctx.session_dir).expect("the record reads").expect("the record is written");
      if stored.pushed_at.is_some() {
        return stored;
      }
      tokio::time::sleep(Duration::from_millis(20)).await;
    }
  })
  .await
  .expect("the child writes main within 60 s");
  assert_ne!(written.sha, sha, "the write is rebased onto the moved main");

  let pid = libc::pid_t::try_from(child.id()).expect("a pid fits pid_t");
  // SAFETY: `pid` is the child's pid, a process this test spawned and has not waited for yet.
  let sent = unsafe { libc::kill(pid, libc::SIGTERM) };
  assert_eq!(sent, 0, "the stop signal is sent to the child");
  let status =
    tokio::task::spawn_blocking(move || child.wait()).await.expect("the wait task ends").expect("the child exits");
  assert!(status.success(), "the child writes its outcome and exits: {status}");
  let outcome = fs::read_to_string(&result).expect("the child wrote its outcome");
  assert_eq!(outcome, "record landing-error", "the child ends with its record: {outcome}");

  let stored = read_landing_record(&ctx.session_dir).expect("the record reads").expect("the record is written");
  assert_eq!(stored.state, STATE_LANDING_ERROR, "the stop ends the record in a landing error");
  assert_eq!(stored.sha, written.sha, "the record names the commit that main holds");
  assert_eq!(stored.pushed_at, written.pushed_at, "the record keeps the write's time");
  let cause = stored.error.unwrap_or_default();
  assert!(cause.contains("stopped by SIGTERM"), "the record names the stop: {cause}");
  let main = git_async(&outside, &["ls-remote", "origin", "refs/heads/main"]).await.expect("main reads");
  assert_eq!(main.split_whitespace().next(), Some(written.sha.as_str()), "main holds the rebased commit");
  assert!(scratch_worktrees(&home).is_empty(), "the stop removed the scratch worktree: {:?}", scratch_worktrees(&home));
}

/// A repeat `land` call after a landing returns the landed record. The queued command rebased the head onto a moved
/// main, so the session's head still holds the landed patch under its old sha and must not start another landing.
#[tokio::test]
#[ignore = "integration"]
async fn a_repeat_land_call_after_a_landing_returns_the_landed_record() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let repo = synthetic_queue_repo(root.path(), "main");
  let origin_url = format!("file://{}", root.path().join("origin.git").display());
  git_ok(&repo, &["remote", "set-url", "origin", &origin_url]);
  let work = task_clone(root.path(), "task");
  git_ok(&repo, &["fetch", "-q", "origin", "task"]);
  let remote_work = task_clone(root.path(), "remote-work");
  // The profile home is the root, as in the repeat-call test above.
  let home = root.path();
  write_task_session(home, SESSION_LANDED_REPEAT, &repo, &work, "task");
  let mut ctx =
    TaskLanding::load(home, SESSION_LANDED_REPEAT, &test_config(home)).await.expect("the task session loads");
  let sha = head(&work);
  write_landing_record(&ctx.session_dir, &queue_record(801, &sha)).expect("the landing record is written");
  let (owner, program_log) = stub_owner(root.path(), &work, SESSION_LANDED_REPEAT);
  ctx.queue_program = owner.program.clone();
  // Main moves before the queued landing, so the landed commit is the head rebased onto it.
  push_main_commit(&remote_work).await.expect("the other landing moves main");
  let remote = QueueRemote::new(&remote_work);
  let registry = RuntimeHooks::new();
  let landed = landed_record(queued_landing(&ctx, &registry, home, &sha, &remote, CADENCE).await, "the queued landing");
  assert_eq!(landed.state, STATE_LANDED_NO_CI);
  assert_ne!(landed.sha, sha, "the landed commit is the head rebased onto the moved main");

  let repeated =
    land_in(&ctx, &registry, home, &LandOptions::default(), &remote).await.expect("the repeat call returns");
  assert_eq!((repeated.state.as_str(), repeated.sha.as_str()), (STATE_LANDED_NO_CI, landed.sha.as_str()));
  // A repo review run without a review start repeats the call: the landed record returns before its refusal is checked.
  let review = review_run_without_start(SESSION_LANDED_REPEAT, &repo);
  let by_review = LandOptions {
    review: crate::landing_caller::ReviewGuard::of_run(home, Some(&review)).expect("the review guard reads"),
    ..LandOptions::default()
  };
  let repeated_by_review =
    land_in(&ctx, &registry, home, &by_review, &remote).await.expect("the review run's repeat call returns");
  assert_eq!(
    (repeated_by_review.state.as_str(), repeated_by_review.sha.as_str()),
    (STATE_LANDED_NO_CI, landed.sha.as_str())
  );
  assert_eq!(head(&work), sha, "the session's worktree keeps its head");
  let registered =
    if program_log.exists() { fs::read_to_string(&program_log).expect("the program log reads") } else { String::new() };
  assert!(!registered.contains("session trigger"), "no second command was registered: {registered}");
}

/// A repeat `land` call reads back a landing whose main moved the change's diff context, so no patch of the head
/// matches the commit that main holds. The base file holds twenty lines: the task changes line 10, and another landing
/// moves line 12, which sits in that change's context. The queued command merged the head onto the moved main, so
/// `git cherry` finds no landed patch, and the merge of the head onto the base that the write replaced is the write's
/// tree.
#[tokio::test]
#[ignore = "integration"]
async fn a_repeat_land_call_reads_back_a_landing_whose_main_moved_the_change_context() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let repo = synthetic_queue_repo(root.path(), "main");
  let numbered: String = (1..=20).map(|line| format!("{line}\n")).collect();
  commit(&repo, "shared.txt", &numbered);
  git_ok(&repo, &["push", "-q", "origin", "main"]);
  let origin_url = format!("file://{}", root.path().join("origin.git").display());
  git_ok(&repo, &["remote", "set-url", "origin", &origin_url]);
  let work = task_clone(root.path(), "task");
  // The task's one commit changes line 10, so its head is one commit ahead of main and needs no squash text.
  fs::write(work.join("shared.txt"), numbered.replace("10\n", "ten\n")).expect("the change is written");
  git_ok(&work, &["commit", "-q", "--amend", "-a", "--no-edit"]);
  git_ok(&work, &["push", "-q", "--force", "origin", "task"]);
  git_ok(&repo, &["fetch", "-q", "origin", "task"]);
  let remote_work = task_clone(root.path(), "remote-work");
  // The profile home is the root, as in the repeat-call test above.
  let home = root.path();
  write_task_session(home, SESSION_DRIFTED_REPEAT, &repo, &work, "task");
  let mut ctx =
    TaskLanding::load(home, SESSION_DRIFTED_REPEAT, &test_config(home)).await.expect("the task session loads");
  let sha = head(&work);
  write_landing_record(&ctx.session_dir, &queue_record(802, &sha)).expect("the landing record is written");
  let (owner, program_log) = stub_owner(root.path(), &work, SESSION_DRIFTED_REPEAT);
  ctx.queue_program = owner.program.clone();
  // Another landing moves main at line 12, which is in the task's change context.
  let mover = root.path().join("mover");
  git_ok(root.path(), &["clone", "-q", &origin_url, mover.to_str().expect("the mover path is UTF-8")]);
  commit(&mover, "shared.txt", &numbered.replace("12\n", "twelve\n"));
  git_ok(&mover, &["push", "-q", "origin", "main"]);
  let remote = QueueRemote::new(&remote_work);
  let registry = RuntimeHooks::new();
  let landed = landed_record(queued_landing(&ctx, &registry, home, &sha, &remote, CADENCE).await, "the queued landing");
  assert_eq!(landed.state, STATE_LANDED_NO_CI);
  assert_ne!(landed.sha, sha, "the write is the head merged onto the moved main");
  git_ok(&work, &["fetch", "-q", "origin", "main"]);
  let cherry = git_async(&work, &["cherry", landed.sha.as_str(), "HEAD"]).await.expect("git cherry reads");
  assert!(cherry.starts_with('+'), "the moved context leaves the head's patch unmatched: {cherry}");

  let repeated = land_in(&ctx, &registry, home, &LandOptions::default(), &remote)
    .await
    .expect("the repeat call reads the landing back, with no body arguments");
  assert_eq!(repeated, landed, "the repeat call returns the landed record");
  assert_eq!(head(&work), sha, "the session's worktree keeps its head");
  let registered =
    if program_log.exists() { fs::read_to_string(&program_log).expect("the program log reads") } else { String::new() };
  assert!(!registered.contains("session trigger"), "no second command was registered: {registered}");
}

/// The tree check that a repeat call reads a landing back by: the head merged onto the base of a write has the write's
/// tree, and stops having it once the head holds a commit of its own.
#[tokio::test]
#[ignore = "integration"]
async fn a_head_merged_onto_its_write_base_has_the_write_tree_until_it_holds_a_commit_of_its_own() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  synthetic_queue_repo(root.path(), "main");
  let work = task_clone(root.path(), "task");
  let base = git_async(&work, &["rev-parse", "origin/main"]).await.expect("the base reads");
  let written = head(&work);
  assert!(squash::merges_to_tree_of(&work, &base, &written).await.expect("the check runs"));

  commit(&work, "two.txt", "two\n");
  assert!(!squash::merges_to_tree_of(&work, &base, &written).await.expect("the check runs"));
}

#[tokio::test]
#[ignore = "integration"]
async fn a_waiter_whose_heartbeat_push_is_declined_keeps_its_entry_and_takes_the_turn() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  gated_repo(root.path(), "main");
  let holder_work = task_clone(root.path(), "holder");
  let b_work = task_clone(root.path(), "task-b");
  let remote_work = task_clone(root.path(), "remote-work");
  let home = root.path().join("home");
  fs::create_dir_all(&home).expect("the home is created");
  let b = venue(&b_work, "task-b", SESSION_B);
  let sha_b = head(&b_work);
  write_landing_record(&b.session_dir, &queue_record(502, &sha_b)).expect("the landing record is written");
  let flag = root.path().join("decline-flag");
  let declined = decline_moves_of_the_flagged_ref(&root.path().join("origin.git"), &flag);
  let remote = QueueRemote::new(&remote_work);
  let site = land_queue::Site::new(b_work.clone());
  let main_tip = git_async(&holder_work, &["rev-parse", "origin/main"]).await.expect("the main tip reads");
  let mut holder = land_queue::Claim::direct(&land_queue::Site::new(holder_work.clone()), 501, &main_tip);
  assert_eq!(holder.take_turn().await.expect("the holder takes the turn"), land_queue::Take::Taken);
  let registry = RuntimeHooks::new();
  let mut b_run = Box::pin(queued_landing(&b, &registry, &home, &sha_b, &remote, CADENCE));
  let b_owner = land_queue::owner_token(SESSION_B).expect("the session id names a token");
  let entry = wait_for_entry(&site, &b_owner, 502, &mut b_run).await;
  // B's heartbeat pushes move its entry, so they are declined while the entry still holds B's sha.
  fs::write(&flag, &entry.refname).expect("the decline flag is written");
  tokio::time::timeout(Duration::from_secs(30), async {
    while !declined.exists() {
      tokio::select! {
        result = b_run.as_mut() => panic!(
          "the waiter ended after its heartbeat was declined: {:?}",
          result.err().map(|error| format!("{error:#}"))
        ),
        _ = tokio::time::sleep(Duration::from_millis(5)) => {}
      }
    }
  })
  .await
  .expect("a heartbeat push was declined within 30 s");
  // The declining stops, so B's take of the turn is not declined; B keeps its place until the holder releases.
  fs::remove_file(&flag).expect("the decline flag is removed");
  let (released, end) = tokio::join!(holder.release(), b_run);
  released.expect("the holder releases the turn");
  assert_eq!(landed_record(end, "B").state, STATE_LANDED);
  assert_eq!(main_subjects(&b_work).await.last().map(String::as_str), Some("task-b.txt"));
}

#[tokio::test]
#[ignore = "integration"]
async fn a_waiter_whose_entry_another_client_removes_re_enters_at_its_key_and_lands() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  gated_repo(root.path(), "main");
  let holder_work = task_clone(root.path(), "holder");
  let b_work = task_clone(root.path(), "task-b");
  let remote_work = task_clone(root.path(), "remote-work");
  let home = root.path().join("home");
  fs::create_dir_all(&home).expect("the home is created");
  let b = venue(&b_work, "task-b", SESSION_B);
  let sha_b = head(&b_work);
  write_landing_record(&b.session_dir, &queue_record(503, &sha_b)).expect("the landing record is written");
  let remote = QueueRemote::new(&remote_work);
  let site = land_queue::Site::new(b_work.clone());
  let main_tip = git_async(&holder_work, &["rev-parse", "origin/main"]).await.expect("the main tip reads");
  let mut holder = land_queue::Claim::direct(&land_queue::Site::new(holder_work.clone()), 504, &main_tip);
  assert_eq!(holder.take_turn().await.expect("the holder takes the turn"), land_queue::Take::Taken);
  let registry = RuntimeHooks::new();
  let mut b_run = Box::pin(queued_landing(&b, &registry, &home, &sha_b, &remote, CADENCE));
  let b_owner = land_queue::owner_token(SESSION_B).expect("the session id names a token");
  let entry = wait_for_entry(&site, &b_owner, 503, &mut b_run).await;
  // Another client removes B's entry while B lives. B's next heartbeat finds it gone and re-enters at its own key.
  let removed = site
    .push(&[land_queue::Change::Delete { refname: entry.refname.clone(), from: entry.sha.clone() }], &[])
    .await
    .expect("the entry is removed");
  assert_eq!(removed, land_queue::Pushed::Done);
  let reentered = wait_for_entry(&site, &b_owner, 503, &mut b_run).await;
  assert_eq!(reentered.refname, entry.refname, "the waiter re-enters at its original key, so its place holds");
  let (released, end) = tokio::join!(holder.release(), b_run);
  released.expect("the holder releases the turn");
  assert_eq!(landed_record(end, "B").state, STATE_LANDED);
  assert_eq!(main_subjects(&b_work).await.last().map(String::as_str), Some("task-b.txt"));
}

/// The sha that origin holds for `refname`, or an empty string when origin holds no such ref.
async fn origin_sha(repo: &Path, refname: &str) -> String {
  let listed = git_async(repo, &["ls-remote", "origin", refname]).await.expect("ls-remote runs");
  listed.split_whitespace().next().unwrap_or_default().to_string()
}

#[tokio::test]
#[ignore = "integration"]
async fn a_refused_heartbeat_is_tried_again_at_once_and_the_entry_takes_the_new_beat() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  gated_repo(root.path(), "main");
  let b_work = task_clone(root.path(), "task-b");
  let sha_b = head(&b_work);
  let name = land_queue::EntryName::new(
    1_795_000_000_000,
    702,
    &land_queue::owner_token(SESSION_B).expect("the session id names a token"),
  );
  let mut claim =
    land_queue::Claim::enter(&land_queue::Site::new(b_work.clone()), &name, &sha_b).await.expect("the waiter enters");
  let before = origin_sha(&b_work, &name.refname()).await;
  let flag = root.path().join("decline-flag");
  let declined = decline_moves_of_the_flagged_ref(&root.path().join("origin.git"), &flag);
  fs::write(&flag, name.refname()).expect("the decline flag is written");
  arm_decline_budget(&flag, 1);
  // The renewal names the moved main tip as its parent, so its heartbeat differs from the one that entered.
  let main_tip = git_async(&b_work, &["rev-parse", "origin/main"]).await.expect("the main tip reads");
  let renewal = claim.renew_on(&main_tip).await.expect("the renewal runs");
  assert_eq!(renewal, land_queue::Renewal::Held, "the refused heartbeat is retried, not removed");
  assert!(declined.exists(), "the first try was declined");
  assert_ne!(origin_sha(&b_work, &name.refname()).await, before, "the retry moved the entry to a new heartbeat");
  assert_eq!(claim.refusals().len(), 1, "one refused try is recorded: {:?}", claim.refusals());
  assert!(claim.refusals()[0].contains("declined by the test"), "git's text is recorded: {:?}", claim.refusals());
  fs::remove_file(&flag).expect("the decline flag is removed");
  claim.release().await.expect("the waiter releases its entry");
}

#[tokio::test]
#[ignore = "integration"]
async fn a_live_owners_read_back_keeps_its_own_entry_when_its_heartbeat_is_old_and_refused() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  gated_repo(root.path(), "main");
  let b_work = task_clone(root.path(), "task-b");
  let sha_b = head(&b_work);
  let name = land_queue::EntryName::new(
    1_795_000_000_000,
    703,
    &land_queue::owner_token(SESSION_E).expect("the session id names a token"),
  );
  let mut claim =
    land_queue::Claim::enter(&land_queue::Site::new(b_work.clone()), &name, &sha_b).await.expect("the owner enters");
  let flag = root.path().join("decline-flag");
  decline_moves_of_the_flagged_ref(&root.path().join("origin.git"), &flag);
  fs::write(&flag, name.refname()).expect("the decline flag is written");
  // The owner's heartbeat is ten minutes old when its refused push reads the queue back. The owner is alive, so its
  // own read must keep the entry it renews rather than delete it.
  land_queue::CLOCK_OFFSET_SECS.with(|offset| offset.set(600));
  let renewal = claim.renew_on(&sha_b).await;
  land_queue::CLOCK_OFFSET_SECS.with(|offset| offset.set(0));
  fs::remove_file(&flag).expect("the decline flag is removed");
  assert_eq!(renewal.expect("the renewal runs"), land_queue::Renewal::Held, "the owner keeps its refs");
  assert!(!origin_sha(&b_work, &name.refname()).await.is_empty(), "origin still holds the owner's entry");
  claim.release().await.expect("the owner releases its entry");
}

#[tokio::test]
#[ignore = "integration"]
async fn a_waiter_whose_one_heartbeat_push_is_refused_keeps_its_entry_and_its_watch_continues() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  gated_repo(root.path(), "main");
  let holder_work = task_clone(root.path(), "holder");
  let b_work = task_clone(root.path(), "task-b");
  let other_work = task_clone(root.path(), "other-client");
  let sha_b = head(&b_work);
  let main_tip = git_async(&holder_work, &["rev-parse", "origin/main"]).await.expect("the main tip reads");
  let mut holder = land_queue::Claim::direct(&land_queue::Site::new(holder_work.clone()), 704, &main_tip);
  assert_eq!(holder.take_turn().await.expect("the holder takes the turn"), land_queue::Take::Taken);
  let owner = land_queue::owner_token(SESSION_B).expect("the session id names a token");
  let name = land_queue::EntryName::new(1_795_000_000_000, 705, &owner);
  let mut waiter = land_queue::Claim::enter(&land_queue::Site::new(b_work.clone()), &name, &sha_b)
    .await
    .expect("the waiter enters behind the holder");
  let flag = root.path().join("decline-flag");
  let declined = decline_moves_of_the_flagged_ref(&root.path().join("origin.git"), &flag);
  fs::write(&flag, name.refname()).expect("the decline flag is written");
  arm_decline_budget(&flag, 1);
  // The watch polls until one of its heartbeats has been refused; each poll must return without an error.
  tokio::time::timeout(Duration::from_secs(30), async {
    while waiter.refusals().is_empty() {
      let step = land_queue::turn_step(&mut waiter, CADENCE).await.expect("the waiter's watch continues");
      assert_eq!(step, land_queue::Step::Waiting, "the holder still has the turn");
      tokio::time::sleep(Duration::from_millis(5)).await;
    }
  })
  .await
  .expect("a heartbeat was refused within 30 s");
  assert!(declined.exists(), "the refused push was declined by origin");
  fs::remove_file(&flag).expect("the decline flag is removed");
  // A second queue client reads the waiter's entry: the refused heartbeat did not let it be pruned.
  let seen = land_queue::Site::new(other_work.clone()).read().await.expect("the second client reads");
  assert!(seen.entry_of(705, &owner).is_some(), "the second client still sees the waiter's entry");
  holder.release().await.expect("the holder releases the turn");
  tokio::time::timeout(Duration::from_secs(30), async {
    while land_queue::turn_step(&mut waiter, CADENCE).await.expect("the waiter's watch continues")
      != land_queue::Step::Held
    {
      tokio::time::sleep(Duration::from_millis(5)).await;
    }
  })
  .await
  .expect("the waiter takes the turn within 30 s");
  assert!(waiter.refusals()[0].contains("declined by the test"), "git's text is recorded: {:?}", waiter.refusals());
  waiter.release().await.expect("the waiter releases the turn");
}

/// Lets the next `pushes` declined pushes of the flagged ref through: each push after that count is passed.
fn arm_decline_budget(flag: &Path, pushes: usize) {
  fs::write(flag.with_file_name("decline-budget"), pushes.to_string()).expect("the decline budget is written");
}

#[tokio::test]
#[ignore = "integration"]
async fn a_holder_whose_heartbeat_is_refused_after_a_newer_call_moved_its_entry_ends_superseded() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  gated_repo(root.path(), "main");
  let a_work = task_clone(root.path(), "task-a");
  let a = venue(&a_work, "task-a", SESSION_A);
  let site = land_queue::Site::new(a_work.clone());
  let sha_a = head(&a_work);
  write_landing_record(&a.session_dir, &queue_record(403, &sha_a)).expect("the landing record is written");
  let owner = land_queue::owner_token(SESSION_A).expect("the session id names a token");
  let name = land_queue::EntryName::new(1_000, 403, &owner);
  let mut claim = land_queue::Claim::enter(&site, &name, &sha_a).await.expect("the holder enters the queue");
  assert_eq!(claim.take_turn().await.expect("the holder takes the turn"), land_queue::Take::Taken);
  // A newer landing call of the same PR writes its record and moves the entry to its head.
  commit(&a_work, "two.txt", "two\n");
  let sha_b = head(&a_work);
  write_landing_record(&a.session_dir, &queue_record(403, &sha_b)).expect("the newer landing record is written");
  land_queue::Claim::enter_or_resume(&site, &name, &sha_b).await.expect("the newer call moves the entry");
  let prev = queue_record(403, &sha_a);
  let registry = RuntimeHooks::new();
  let lane = Lane {
    ctx: &a,
    registry: &registry,
    home: root.path(),
    prev: &prev,
    gated: true,
    cadence: CADENCE,
    queued: &sha_a,
  };
  // The holder's heartbeat is due and origin refuses it: the entry now holds the newer call's heartbeat.
  tokio::time::sleep(CADENCE.beat * 2).await;
  let end = keep_turn_alive(&lane, &mut claim, &sha_a).await.expect("the superseded holder ends without an error");
  assert!(matches!(end, Some(QueueEnd::Superseded)), "a newer call superseded the holder");
  let view = site.read().await.expect("the queue reads");
  assert!(view.turn.is_none(), "the superseded holder released the turn");
  assert_eq!(view.entry_of(403, &owner).map(|(_, beat)| beat.parent.clone()), Some(sha_b));
}

#[tokio::test]
#[ignore = "integration"]
async fn a_round_waiter_whose_heartbeats_are_declined_reaches_its_bound_and_removes_its_entry() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  synthetic_queue_repo(root.path(), "main");
  let round_work = task_clone(root.path(), "round");
  let holder_work = task_clone(root.path(), "holder");
  let site = land_queue::Site::new(round_work.clone());
  let round_head = head(&round_work);
  // The round's owner key is its launch id, which the entry carries as it is.
  let launch = "20261127T120000-4242-fc8d9d";
  let order_ms = 1_795_000_000_000;
  let main_tip = git_async(&holder_work, &["rev-parse", "origin/main"]).await.expect("the main tip reads");
  let mut holder = land_queue::Claim::direct(&land_queue::Site::new(holder_work.clone()), 700, &main_tip);
  assert_eq!(holder.take_turn().await.expect("the holder takes the turn"), land_queue::Take::Taken);
  // The round's entry is queued first, so its heartbeat pushes move it while it still holds the round's sha.
  let name = land_queue::EntryName::new(order_ms, 701, launch);
  land_queue::Claim::enter(&site, &name, &round_head).await.expect("the round's entry enters");
  let flag = root.path().join("decline-flag");
  let declined = decline_moves_of_the_flagged_ref(&root.path().join("origin.git"), &flag);
  fs::write(&flag, name.refname()).expect("the decline flag is written");

  let bound = Duration::from_millis(1500);
  let started = Instant::now();
  let acquired = land_queue::merge::acquire(
    &site,
    launch,
    701,
    &round_head,
    land_queue::QueueOrder::Timed(order_ms),
    bound,
    CADENCE,
  )
  .await
  .expect("the round's wait ends at its bound");
  let waited = started.elapsed();
  assert_eq!(acquired, land_queue::merge::Acquired::BoundReached { last_read_error: None });
  assert!(waited >= bound && waited < bound + Duration::from_secs(3), "the wait ended at its bound: {waited:?}");
  assert!(declined.exists(), "the heartbeat pushes were declined while the entry held the round's sha");
  let view = site.read().await.expect("the queue reads");
  assert!(view.entry_of(701, launch).is_none(), "the bound removed the round's entry");
  holder.release().await.expect("the holder releases the turn");
}

/// Pushes a heartbeat commit on `parent` as `refname`, stamped `age_secs` seconds in the past: the queue reads it as an
/// owner's run that stopped renewing, once that age passes its dead bound.
fn push_stale_beat(repo: &Path, parent: &str, refname: &str, age_secs: i64) {
  let stamp = format!("@{} +0000", OffsetDateTime::now_utc().unix_timestamp() - age_secs);
  let output = Command::new("git")
    .arg("-C")
    .arg(repo)
    .args(["-c", "commit.gpgsign=false", "commit-tree", "--no-gpg-sign", "4b825dc642cb6eb9a060e54bf8d69288fbee4904"])
    .args(["-p", parent, "-m", refname])
    .env("GIT_AUTHOR_NAME", "charliebot land queue")
    .env("GIT_AUTHOR_EMAIL", "land-queue@charliebot.invalid")
    .env("GIT_COMMITTER_NAME", "charliebot land queue")
    .env("GIT_COMMITTER_EMAIL", "land-queue@charliebot.invalid")
    .env("GIT_AUTHOR_DATE", &stamp)
    .env("GIT_COMMITTER_DATE", &stamp)
    .output()
    .expect("git commit-tree runs");
  assert!(output.status.success(), "commit-tree failed: {}", String::from_utf8_lossy(&output.stderr));
  let sha = String::from_utf8_lossy(&output.stdout).trim().to_string();
  git_ok(repo, &["push", "-q", "--force", "origin", &format!("{sha}:{refname}")]);
}

#[tokio::test]
#[ignore = "integration"]
async fn a_stale_heartbeat_is_pruned_from_the_entry_and_the_turn() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let repo = gated_repo(root.path(), "main");
  let parent = head(&repo);
  let stale = |refname: &str| push_stale_beat(&repo, &parent, refname, 600);
  let session_e = land_queue::owner_token(SESSION_E).expect("the session id names a token");
  let entry_e = land_queue::EntryName::new(1_795_000_000_000, 7, &session_e);
  stale(&entry_e.refname());
  stale(land_queue::TURN_REF);
  let site = land_queue::Site::new(repo.clone());
  let view = site.read().await.expect("the queue reads and prunes");
  assert!(view.turn.is_none(), "the stale turn is pruned");
  assert!(view.entries.is_empty(), "the stale entry is pruned");
  let left = git_async(&repo, &["ls-remote", "origin", land_queue::TURN_REF, "refs/land-queue/*"])
    .await
    .expect("ls-remote runs");
  assert!(left.is_empty(), "origin holds no stale queue refs: {left}");
}

#[tokio::test]
#[ignore = "integration"]
async fn a_landing_takes_over_a_stale_turn_an_earlier_run_of_its_owner_left() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let repo = gated_repo(root.path(), "main");
  let parent = head(&repo);
  let b_work = task_clone(root.path(), "task-b");
  let sha_b = head(&b_work);
  let stale = |subject: &str, refname: &str| {
    let stamp = format!("@{} +0000", OffsetDateTime::now_utc().unix_timestamp() - 600);
    let output = Command::new("git")
      .arg("-C")
      .arg(&repo)
      .args(["-c", "commit.gpgsign=false", "commit-tree", "--no-gpg-sign", "4b825dc642cb6eb9a060e54bf8d69288fbee4904"])
      .args(["-p", &parent, "-m", subject])
      .env("GIT_AUTHOR_NAME", "charliebot land queue")
      .env("GIT_AUTHOR_EMAIL", "land-queue@charliebot.invalid")
      .env("GIT_COMMITTER_NAME", "charliebot land queue")
      .env("GIT_COMMITTER_EMAIL", "land-queue@charliebot.invalid")
      .env("GIT_AUTHOR_DATE", &stamp)
      .env("GIT_COMMITTER_DATE", &stamp)
      .output()
      .expect("git commit-tree runs");
    assert!(output.status.success(), "commit-tree failed: {}", String::from_utf8_lossy(&output.stderr));
    let sha = String::from_utf8_lossy(&output.stdout).trim().to_string();
    git_ok(&repo, &["push", "-q", "--force", "origin", &format!("{sha}:{refname}")]);
  };
  // The owner's earlier run crashed while it held the turn: both beats name the holder, and their heartbeats are
  // stale. No other queue client runs, so only this owner's own reads can prune them.
  let owner = land_queue::owner_token(SESSION_B).expect("the session id names a token");
  let entry = land_queue::EntryName::new(1_795_000_000_000, 706, &owner);
  stale(&entry.refname(), &entry.refname());
  stale(&entry.refname(), land_queue::TURN_REF);
  let site = land_queue::Site::new(b_work.clone());
  let acquired = land_queue::merge::acquire(
    &site,
    &owner,
    706,
    &sha_b,
    land_queue::QueueOrder::Timed(1_795_000_000_000),
    Duration::from_secs(5),
    CADENCE,
  )
  .await
  .expect("the wait ends");
  assert_eq!(acquired, land_queue::merge::Acquired::Held, "the claim takes over the turn its earlier run left stale");
  land_queue::merge::release(&site, &owner, 706).await.expect("the takeover releases its refs");
}

#[tokio::test]
#[ignore = "integration"]
async fn a_main_push_from_outside_starts_another_rebase_round() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  gated_repo(root.path(), "main");
  let work = task_clone(root.path(), "task");
  let remote_work = task_clone(root.path(), "remote-work");
  let home = root.path().join("home");
  fs::create_dir_all(&home).expect("the home is created");
  let ctx = venue(&work, "task", SESSION_F);
  let sha = head(&work);
  write_landing_record(&ctx.session_dir, &queue_record(501, &sha)).expect("the landing record is written");
  let remote = QueueRemote::new(&remote_work);
  // Main moves from outside once, just before the holder's first write of main, so that push is refused.
  let log = root.path().join("moved.log");
  let flag = root.path().join("moved.flag");
  install_main_mover(&work, &remote_work, &log, Some(&flag));
  let end =
    queued_landing(&ctx, &RuntimeHooks::new(), &home, &sha, &remote, CADENCE).await.expect("the landing recovers");
  let record = landed_record(Ok(end), "A");
  assert_eq!(record.state, STATE_LANDED);
  let moved = fs::read_to_string(&log).expect("the mover logged its commit");
  assert_eq!(moved.lines().count(), 1, "one outside push moved main");
  let moved = moved.trim().to_string();
  let subjects = main_subjects(&work).await;
  assert!(subjects.contains(&"task.txt".to_string()), "{subjects:?}");
  let tip = git_async(&work, &["rev-parse", "origin/main"]).await.expect("the tip reads");
  assert_eq!(tip, record.sha, "the landed commit is main's tip");
  let ancestry = Command::new("git")
    .arg("-C")
    .arg(&work)
    .args(["merge-base", "--is-ancestor", &moved, &record.sha])
    .status()
    .expect("git runs");
  assert!(ancestry.success(), "the outside commit stays under the landing");
}

/// Installs a pre-push hook in `repo` that, on each push of main, moves origin's main from `outside` first and logs the
/// commit it pushed to `log`. With `flag`, the hook moves main once: the first run creates the flag and later runs
/// pass. The push that follows the move is refused by its lease, which starts another rebase round.
fn install_main_mover(repo: &Path, outside: &Path, log: &Path, flag: Option<&Path>) {
  let guard = match flag {
    Some(flag) => format!("[ ! -e '{}' ] && touch '{}'", flag.display(), flag.display()),
    None => "true".to_string(),
  };
  let outside = outside.display();
  let script = format!(
    "#!/bin/sh\n\
     unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE\n\
     while read local_ref local_sha remote_ref remote_sha; do\n\
       if [ \"$remote_ref\" = refs/heads/main ] && {guard}; then\n\
         git -C '{outside}' fetch -q origin main || exit 1\n\
         tree=$(git -C '{outside}' rev-parse 'origin/main^{{tree}}') || exit 1\n\
         commit=$(git -C '{outside}' -c user.name=Synthetic -c user.email=synthetic@example.test \\\n\
           commit-tree \"$tree\" -p origin/main -m 'outside main move') || exit 1\n\
         git -C '{outside}' push -q origin \"$commit:refs/heads/main\" || exit 1\n\
         echo \"$commit\" >> '{}'\n\
       fi\n\
     done\n\
     exit 0\n",
    log.display()
  );
  let hook = repo.join(".git/hooks/pre-push");
  write_executable(&hook, script);
}

#[tokio::test]
#[ignore = "integration"]
async fn a_queued_merge_with_a_moved_base_lands_as_one_commit_on_the_base() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  gated_repo(root.path(), "main");
  let work = task_clone(root.path(), "task");
  let remote_work = task_clone(root.path(), "remote-work");
  task_clone(root.path(), "side");
  git_ok(&work, &["fetch", "-q", "origin", "side"]);
  git_ok(&work, &["merge", "-q", "--no-ff", "origin/side", "-m", "Merge side"]);
  git_ok(&work, &["push", "-q", "origin", "task"]);
  let sha = head(&work);
  let ctx = venue(&work, "task", SESSION_F);
  let home = root.path().join("home");
  fs::create_dir_all(&home).expect("the home is created");
  write_landing_record(&ctx.session_dir, &queue_record(504, &sha)).expect("the landing record is written");
  let base = push_main_commit(&remote_work).await.expect("main moves");
  let expected_tree = merge_squash_tree(root.path(), "origin/main", "origin/task");
  let mut remote = QueueRemote::new(&remote_work);
  remote.pr_text = Some(("Merged work".to_string(), "Both branches, one commit.".to_string()));

  let end =
    queued_landing(&ctx, &RuntimeHooks::new(), &home, &sha, &remote, CADENCE).await.expect("the queued merge lands");

  let record = landed_record(Ok(end), "A");
  assert_eq!(record.state, STATE_LANDED);
  let origin = root.path().join("origin.git");
  assert_eq!(git_async(&origin, &["rev-parse", "refs/heads/main^"]).await.unwrap(), base, "main gains one commit");
  assert_eq!(
    git_async(&origin, &["rev-parse", "refs/heads/main^{tree}"]).await.unwrap(),
    expected_tree,
    "the commit holds the tree that git merge --squash gives"
  );
  let message = git_async(&origin, &["log", "-1", "--format=%B", "refs/heads/main"]).await.unwrap();
  assert!(message.starts_with("Merged work\n\nBoth branches, one commit.\n\n"), "{message}");
  assert!(message.contains("- task.txt") && message.contains("- side.txt"), "{message}");
}

/// A queued head of two commits, from a landing that predates the squash, lands as one commit: the title and body of its
/// draft PR, the squashed subjects, and the head's tree.
#[tokio::test]
#[ignore = "integration"]
async fn a_queued_head_of_several_commits_publishes_one_squash_commit_under_its_pr_text() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  gated_repo(root.path(), "main");
  let work = task_clone(root.path(), "task");
  let remote_work = task_clone(root.path(), "remote-work");
  let home = root.path().join("home");
  fs::create_dir_all(&home).expect("the home is created");
  let ctx = venue(&work, "task", SESSION_F);
  commit_with_message(&work, "second.txt", "second\n", "Second change");
  let sha = head(&work);
  let base = git_async(&root.path().join("origin.git"), &["rev-parse", "refs/heads/main"]).await.expect("main reads");
  write_landing_record(&ctx.session_dir, &queue_record(502, &sha)).expect("the landing record is written");
  let mut remote = QueueRemote::new(&remote_work);
  remote.pr_text = Some(("Routing change".to_string(), "Both commits make one routing change.".to_string()));

  let end = queued_landing(&ctx, &RuntimeHooks::new(), &home, &sha, &remote, CADENCE)
    .await
    .expect("the queued landing completes");

  let record = landed_record(Ok(end), "A");
  assert_eq!(record.state, STATE_LANDED);
  let main = git_async(&root.path().join("origin.git"), &["rev-parse", "refs/heads/main"]).await.expect("main reads");
  assert_eq!(main, record.sha, "the squash commit is main's tip");
  let parent =
    git_async(&root.path().join("origin.git"), &["rev-parse", "refs/heads/main^"]).await.expect("parent reads");
  assert_eq!(parent, base, "main gains one commit over its base");
  let tree =
    git_async(&root.path().join("origin.git"), &["rev-parse", "refs/heads/main^{tree}"]).await.expect("tree reads");
  let head_tree = git_async(&work, &["rev-parse", &format!("{sha}^{{tree}}")]).await.expect("head tree reads");
  assert_eq!(tree, head_tree, "the squash commit holds the head's tree");
  let message = git_async(&root.path().join("origin.git"), &["log", "-1", "--format=%B", "refs/heads/main"])
    .await
    .expect("the message reads");
  assert_eq!(
    message, "Routing change\n\nBoth commits make one routing change.\n\n- task.txt\n- Second change",
    "the message is the PR's title and body, then the squashed subjects"
  );
}

/// A queued head of several commits with no draft PR has no squash text, so its queued landing is refused by name and
/// main does not move.
#[tokio::test]
#[ignore = "integration"]
async fn a_queued_head_of_several_commits_without_a_draft_pr_is_refused_by_name() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  gated_repo(root.path(), "main");
  let work = task_clone(root.path(), "task");
  let remote_work = task_clone(root.path(), "remote-work");
  let home = root.path().join("home");
  fs::create_dir_all(&home).expect("the home is created");
  let ctx = venue(&work, "task", SESSION_F);
  commit_with_message(&work, "second.txt", "second\n", "Second change");
  let sha = head(&work);
  let origin = root.path().join("origin.git");
  let base = git_async(&origin, &["rev-parse", "refs/heads/main"]).await.expect("main reads");
  let record = LandingRecord { pr_url: None, ..queue_record(503, &sha) };
  write_landing_record(&ctx.session_dir, &record).expect("the landing record is written");
  let remote = QueueRemote::new(&remote_work);

  let error = match queued_landing(&ctx, &RuntimeHooks::new(), &home, &sha, &remote, CADENCE).await {
    Err(error) => format!("{error:#}"),
    Ok(_) => panic!("a head with no draft PR must not land"),
  };

  assert!(error.contains(SESSION_F) && error.contains("2 commits") && error.contains("--title"), "{error}");
  assert_eq!(git_async(&origin, &["rev-parse", "refs/heads/main"]).await.expect("main reads"), base, "main holds");
}

#[tokio::test]
#[ignore = "integration"]
async fn a_pr_merge_takes_the_turn_directly_and_completes_from_the_queue() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  gated_repo(root.path(), "main");
  let work = task_clone(root.path(), "task");
  let site = land_queue::Site::new(work.clone());
  let head = head(&work);
  let direct_marker = root.path().join("direct-marker");
  let direct_cmd = format!("printf '%s' \"$CHARLIEBOT_LAND_TURN\" > {}", direct_marker.display());
  let (direct_owner, _log) = stub_owner(root.path(), &work, SESSION_DIRECT);
  let gate = land_queue::merge::pr_merge_gate(
    &site,
    Some(&direct_owner),
    601,
    "synthetic/synthetic",
    false,
    &head,
    Some(&direct_cmd),
    None,
    CADENCE,
    land_queue::QueueOrder::Timed(1),
  )
  .await
  .expect("the gate answers");
  assert_eq!(gate, land_queue::merge::MergeGate::Ran(0));
  assert_eq!(fs::read_to_string(&direct_marker).expect("the marker reads"), "direct pr 601");
  assert!(site.read().await.expect("the queue reads").turn.is_none(), "the direct merge released the turn");

  // With the turn held, the same call queues and its wake completes the merge.
  let mut holder = land_queue::Claim::direct(&site, 602, &head);
  assert_eq!(holder.take_turn().await.expect("the holder takes the turn"), land_queue::Take::Taken);
  let queued_marker = root.path().join("queued-marker");
  let queued_cmd = format!("printf '%s' \"$CHARLIEBOT_LAND_TURN\" > {}", queued_marker.display());
  let (queued_owner, _log) = stub_owner(root.path(), &work, SESSION_QUEUED);
  let gate = land_queue::merge::pr_merge_gate(
    &site,
    Some(&queued_owner),
    601,
    "synthetic/synthetic",
    false,
    &head,
    Some(&queued_cmd),
    None,
    CADENCE,
    land_queue::QueueOrder::Timed(5),
  )
  .await
  .expect("the gate answers");
  assert_eq!(gate, land_queue::merge::MergeGate::Queued);
  let view = site.read().await.expect("the queue reads");
  let queued_key = land_queue::owner_token(SESSION_QUEUED).expect("the session id names a token");
  let (entry, _) = view.entry_of(601, &queued_key).expect("the queued merge entered the queue").clone();
  let mut runner = Box::pin(land_queue::merge::run_pr_merge_queued(
    &site,
    &queued_owner,
    "synthetic/synthetic",
    601,
    &queued_cmd,
    ReadyDraftState,
    CADENCE,
    Duration::from_secs(30),
  ));
  tokio::select! {
    result = &mut runner => panic!("the merge ran before the turn was free: {:?}", result.err().map(|error| format!("{error:#}"))),
    _ = tokio::time::sleep(Duration::from_millis(50)) => {}
  }
  holder.release().await.expect("the holder releases");
  assert_eq!(runner.await.expect("the queued merge ends"), 0);
  assert_eq!(fs::read_to_string(&queued_marker).expect("the marker reads"), entry.refname());
  let view = site.read().await.expect("the queue reads");
  assert!(view.turn.is_none() && view.entries.is_empty(), "the queued merge released the turn and its entry");
}

// The merge-side exits that end in an error release their own refs. A merge command with a NUL byte cannot start: the
// process takes its arguments as C strings, so the spawn fails after the turn is taken.

#[tokio::test]
#[ignore = "integration"]
async fn a_direct_merge_whose_command_cannot_start_releases_the_turn_it_took() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  gated_repo(root.path(), "main");
  let work = task_clone(root.path(), "task");
  let site = land_queue::Site::new(work.clone());
  let head = head(&work);

  let error = land_queue::merge::pr_merge_gate(
    &site,
    None,
    611,
    "synthetic/synthetic",
    false,
    &head,
    Some("true\0"),
    None,
    CADENCE,
    land_queue::QueueOrder::Timed(1),
  )
  .await
  .expect_err("a merge command that cannot start ends the gate in an error");
  assert!(format!("{error:#}").contains("could not start the merge command"), "{error:#}");
  let view = site.read().await.expect("the queue reads");
  assert!(view.turn.is_none() && view.entries.is_empty(), "the failed merge released the turn it took");
}

#[tokio::test]
#[ignore = "integration"]
async fn a_queued_merge_whose_command_cannot_start_removes_its_entry_and_names_the_cause() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  gated_repo(root.path(), "main");
  let work = task_clone(root.path(), "task");
  let site = land_queue::Site::new(work.clone());
  let head = head(&work);
  let mut holder = land_queue::Claim::direct(&site, 612, &head);
  assert_eq!(holder.take_turn().await.expect("the holder takes the turn"), land_queue::Take::Taken);
  let (owner, _log) = stub_owner(root.path(), &work, SESSION_QUEUED);
  let key = owner.token().expect("the session id names a token");
  assert_eq!(
    land_queue::merge::pr_merge_gate(
      &site,
      Some(&owner),
      613,
      "synthetic/synthetic",
      false,
      &head,
      Some("true"),
      None,
      CADENCE,
      land_queue::QueueOrder::Timed(5),
    )
    .await
    .expect("the merge queues"),
    land_queue::merge::MergeGate::Queued
  );
  holder.release().await.expect("the holder releases the turn");

  let error = land_queue::merge::run_pr_merge_queued(
    &site,
    &owner,
    "synthetic/synthetic",
    613,
    "true\0",
    ReadyDraftState,
    CADENCE,
    Duration::from_secs(30),
  )
  .await
  .expect_err("a queued merge whose command cannot start ends in an error");
  assert!(format!("{error:#}").contains("could not start the merge command"), "{error:#}");
  let view = site.read().await.expect("the queue reads");
  assert!(
    view.entry_of(613, &key).is_none() && view.turn.is_none(),
    "the failed queued merge removed its entry and the turn it took"
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn a_queued_merge_whose_wake_cannot_register_removes_its_entry_and_keeps_the_holders_turn() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  gated_repo(root.path(), "main");
  let work = task_clone(root.path(), "task");
  let site = land_queue::Site::new(work.clone());
  let head = head(&work);
  let mut holder = land_queue::Claim::direct(&site, 612, &head);
  assert_eq!(holder.take_turn().await.expect("the holder takes the turn"), land_queue::Take::Taken);
  let (mut owner, _log) = stub_owner(root.path(), &work, SESSION_QUEUED);
  let key = owner.token().expect("the session id names a token");
  owner.program = root.path().join("no-such-charliebot");

  let error = land_queue::merge::pr_merge_gate(
    &site,
    Some(&owner),
    613,
    "synthetic/synthetic",
    false,
    &head,
    Some("true"),
    None,
    CADENCE,
    land_queue::QueueOrder::Timed(5),
  )
  .await
  .expect_err("a wake that cannot register ends the gate in an error");
  assert!(format!("{error:#}").contains("failed to start"), "{error:#}");
  let view = site.read().await.expect("the queue reads");
  assert!(view.entry_of(613, &key).is_none(), "the gate removed the entry it queued");
  assert!(view.turn.as_ref().is_some_and(|turn| turn.holder == holder.holder), "the holder keeps its turn");
  holder.release().await.expect("the holder releases the turn");
}

/// Routes every ls-remote and fetch of the clone `work` through a script in place of `git upload-pack`, which runs
/// `body` on each call.
fn reads_through_stub(root: &Path, work: &Path, body: &str) {
  let script = root.join("upload-pack-stub.sh");
  write_executable(&script, format!("#!/bin/sh\n{body}\n"));
  git_ok(work, &["config", "remote.origin.uploadpack", script.to_str().expect("the script path is UTF-8")]);
}

/// `reads_through_stub` for a clone whose first read runs `first`, and whose later reads run the real upload-pack.
fn first_read_through_stub(root: &Path, work: &Path, first: &str) {
  let mark = root.join("upload-pack-stub.marked");
  let body =
    format!("if [ ! -e '{mark}' ]; then : > '{mark}'; {first}; fi\nexec git upload-pack \"$@\"", mark = mark.display());
  reads_through_stub(root, work, &body);
}

/// A foreground wait whose first queue read fails is not lost: the read is tried again at the next poll, and the wait
/// gains the turn once the holder releases it.
#[tokio::test]
#[ignore = "integration"]
async fn a_foreground_wait_keeps_its_entry_through_one_failed_queue_read() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  synthetic_queue_repo(root.path(), "main");
  let round_work = task_clone(root.path(), "round");
  let holder_work = task_clone(root.path(), "holder");
  let site = land_queue::Site::new(round_work.clone());
  let round_head = head(&round_work);
  let main_tip = git_async(&holder_work, &["rev-parse", "origin/main"]).await.expect("the main tip reads");
  let mut holder = land_queue::Claim::direct(&land_queue::Site::new(holder_work.clone()), 720, &main_tip);
  assert_eq!(holder.take_turn().await.expect("the holder takes the turn"), land_queue::Take::Taken);
  first_read_through_stub(
    root.path(),
    &round_work,
    "echo 'fatal: Could not read from remote repository.' >&2; exit 128",
  );

  let launch = "20261210T120000-4343-aa11bb";
  let mut run = Box::pin(land_queue::merge::acquire(
    &site,
    launch,
    721,
    &round_head,
    land_queue::QueueOrder::Timed(1_795_000_000_000),
    Duration::from_secs(10),
    CADENCE,
  ));
  wait_for_entry(&land_queue::Site::new(holder_work.clone()), launch, 721, &mut run).await;
  holder.release().await.expect("the holder releases the turn");
  let acquired = run.await.expect("the wait gains the turn after the failed read");

  assert_eq!(acquired, land_queue::merge::Acquired::Held);
  let view = site.read().await.expect("the queue reads");
  let (name, _) = view.entry_of(721, launch).expect("the wait keeps its entry");
  assert!(view.turn.as_ref().is_some_and(|turn| turn.holder == name.refname()), "the wait holds the turn");
}

/// Reads that keep failing end the wait at its bound, with the last read error and no turn. The entry is never queued
/// because the queue was never read, so the bound removes none.
#[tokio::test]
#[ignore = "integration"]
async fn a_foreground_wait_whose_queue_reads_keep_failing_ends_at_its_bound_with_the_last_error() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  synthetic_queue_repo(root.path(), "main");
  let round_work = task_clone(root.path(), "round");
  let holder_work = task_clone(root.path(), "holder");
  let site = land_queue::Site::new(round_work.clone());
  let round_head = head(&round_work);
  let main_tip = git_async(&holder_work, &["rev-parse", "origin/main"]).await.expect("the main tip reads");
  let mut holder = land_queue::Claim::direct(&land_queue::Site::new(holder_work.clone()), 720, &main_tip);
  assert_eq!(holder.take_turn().await.expect("the holder takes the turn"), land_queue::Take::Taken);
  reads_through_stub(root.path(), &round_work, "echo 'fatal: Could not read from remote repository.' >&2; exit 128");

  let launch = "20261210T120000-4343-aa11bb";
  let started = Instant::now();
  let acquired = land_queue::merge::acquire(
    &site,
    launch,
    722,
    &round_head,
    land_queue::QueueOrder::Timed(1_795_000_000_000),
    Duration::from_secs(1),
    CADENCE,
  )
  .await
  .expect("the wait ends at its bound, not with the read error");

  assert!(started.elapsed() >= Duration::from_secs(1), "the wait ended before its bound");
  let land_queue::merge::Acquired::BoundUnread { last_read_error: Some(last_read_error) } = acquired else {
    panic!("the wait ends unread at its bound with its last read error, got {acquired:?}");
  };
  assert!(last_read_error.contains("Could not read from remote repository"), "{last_read_error}");
  git_ok(&round_work, &["config", "--unset", "remote.origin.uploadpack"]);
  let view = site.read().await.expect("the queue reads once the stub is gone");
  assert!(view.entry_of(722, launch).is_none(), "the wait never queued an entry");
  assert!(view.turn.as_ref().is_some_and(|turn| turn.holder == holder.holder), "the holder keeps its turn");
  holder.release().await.expect("the holder releases the turn");
}

/// A queue read that hangs past its limit is a failed read: the wait keeps its entry and gains the turn at a later poll.
#[tokio::test]
#[ignore = "integration"]
async fn a_foreground_wait_keeps_its_entry_through_one_timed_out_queue_read() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  synthetic_queue_repo(root.path(), "main");
  let round_work = task_clone(root.path(), "round");
  let holder_work = task_clone(root.path(), "holder");
  let site = land_queue::Site::with_read_limit(round_work.clone(), Duration::from_millis(300));
  let round_head = head(&round_work);
  let main_tip = git_async(&holder_work, &["rev-parse", "origin/main"]).await.expect("the main tip reads");
  let mut holder = land_queue::Claim::direct(&land_queue::Site::new(holder_work.clone()), 720, &main_tip);
  assert_eq!(holder.take_turn().await.expect("the holder takes the turn"), land_queue::Take::Taken);
  first_read_through_stub(root.path(), &round_work, HANG);

  let launch = "20261210T120000-4343-aa11bb";
  let mut run = Box::pin(land_queue::merge::acquire(
    &site,
    launch,
    723,
    &round_head,
    land_queue::QueueOrder::Timed(1_795_000_000_000),
    Duration::from_secs(10),
    CADENCE,
  ));
  wait_for_entry(&land_queue::Site::new(holder_work.clone()), launch, 723, &mut run).await;
  holder.release().await.expect("the holder releases the turn");
  let acquired = run.await.expect("the wait gains the turn after the timed-out read");

  assert_eq!(acquired, land_queue::merge::Acquired::Held);
}

/// A refusal that is not a read failure, here the queue remote's permission error, ends the wait at once.
#[tokio::test]
#[ignore = "integration"]
async fn a_foreground_wait_refused_by_the_queue_remote_ends_at_once() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  synthetic_queue_repo(root.path(), "main");
  let round_work = task_clone(root.path(), "round");
  let site = land_queue::Site::new(round_work.clone());
  let round_head = head(&round_work);
  reads_through_stub(root.path(), &round_work, "echo 'Permission denied (publickey).' >&2; exit 255");

  let started = Instant::now();
  let error = land_queue::merge::acquire(
    &site,
    "20261210T120000-4343-aa11bb",
    724,
    &round_head,
    land_queue::QueueOrder::Timed(1_795_000_000_000),
    Duration::from_secs(30),
    CADENCE,
  )
  .await
  .expect_err("the permission error ends the wait");

  assert!(format!("{error:#}").contains("Permission denied"), "{error:#}");
  assert!(started.elapsed() < Duration::from_secs(10), "the wait retried a permission error");
}

#[tokio::test]
#[ignore = "integration"]
async fn a_queued_merge_whose_queue_read_fails_while_it_waits_removes_its_entry() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  gated_repo(root.path(), "main");
  let work = task_clone(root.path(), "task");
  let site = land_queue::Site::new(work.clone());
  let head = head(&work);
  let mut holder = land_queue::Claim::direct(&site, 612, &head);
  assert_eq!(holder.take_turn().await.expect("the holder takes the turn"), land_queue::Take::Taken);
  let (owner, _log) = stub_owner(root.path(), &work, SESSION_QUEUED);
  let key = owner.token().expect("the session id names a token");
  assert_eq!(
    land_queue::merge::pr_merge_gate(
      &site,
      Some(&owner),
      613,
      "synthetic/synthetic",
      false,
      &head,
      Some("true"),
      None,
      CADENCE,
      land_queue::QueueOrder::Timed(5),
    )
    .await
    .expect("the merge queues"),
    land_queue::merge::MergeGate::Queued
  );
  let gated = site.read().await.expect("the queue reads").entry_of(613, &key).expect("the entry is queued").1.clone();
  let mut run = Box::pin(land_queue::merge::run_pr_merge_queued(
    &site,
    &owner,
    "synthetic/synthetic",
    613,
    "true",
    ReadyDraftState,
    CADENCE,
    Duration::from_secs(2),
  ));
  // The command renews its heartbeat only once it holds its claim and waits, so the entry moves off the sha the gate
  // wrote. The reads fail from then on.
  tokio::time::timeout(Duration::from_secs(30), async {
    loop {
      let moved =
        site.read().await.expect("the queue reads").entry_of(613, &key).is_some_and(|(_, beat)| beat.sha != gated.sha);
      if moved {
        return;
      }
      tokio::select! {
        result = run.as_mut() => panic!(
          "the queued merge ended before it waited: {:?}",
          result.err().map(|error| format!("{error:#}"))
        ),
        _ = tokio::time::sleep(Duration::from_millis(5)) => {}
      }
    }
  })
  .await
  .expect("the queued merge renewed its heartbeat within 30 s");
  let error = fail_reads_then(&work, &root.path().join("origin.git"), run).await;

  assert!(format!("{error:#}").contains("git ls-remote"), "{error:#}");
  let view = site.read().await.expect("the queue reads");
  assert!(view.entry_of(613, &key).is_none(), "the failed queued merge removed its entry");
  holder.release().await.expect("the holder releases the turn");
}

/// A queued merge whose first queue read fails is not lost: the read is tried again at the next poll, and the merge
/// runs from the turn.
#[tokio::test]
#[ignore = "integration"]
async fn a_queued_merge_keeps_its_entry_through_one_failed_queue_read() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  gated_repo(root.path(), "main");
  let work = task_clone(root.path(), "task");
  let site = land_queue::Site::new(work.clone());
  let head = head(&work);
  let mut holder = land_queue::Claim::direct(&site, 614, &head);
  assert_eq!(holder.take_turn().await.expect("the holder takes the turn"), land_queue::Take::Taken);
  let (owner, _log) = stub_owner(root.path(), &work, SESSION_QUEUED);
  assert_eq!(
    land_queue::merge::pr_merge_gate(
      &site,
      Some(&owner),
      615,
      "synthetic/synthetic",
      false,
      &head,
      Some("true"),
      None,
      CADENCE,
      land_queue::QueueOrder::Timed(5),
    )
    .await
    .expect("the merge queues"),
    land_queue::merge::MergeGate::Queued
  );
  holder.release().await.expect("the holder releases the turn");
  first_read_through_stub(root.path(), &work, "echo 'fatal: Could not read from remote repository.' >&2; exit 128");

  let marker = root.path().join("merged.marker");
  let merge_cmd = format!("touch '{}'", marker.display());
  let merged = land_queue::merge::run_pr_merge_queued(
    &site,
    &owner,
    "synthetic/synthetic",
    615,
    &merge_cmd,
    ReadyDraftState,
    CADENCE,
    Duration::from_secs(30),
  )
  .await
  .expect("the queued merge keeps its entry through the failed read and runs");

  assert_eq!(merged, 0, "the queued merge exits 0");
  assert!(marker.exists(), "the queued merge ran its merge command");
}

/// Makes origin's reads fail while its pushes still reach it, then drives `run` to its end. The push URL keeps the
/// release of the run's refs working, so the refs it removes are the ones it held when its read failed.
async fn fail_reads_then<T, F>(worktree: &Path, origin: &Path, run: Pin<Box<F>>) -> anyhow::Error
where
  F: Future<Output = anyhow::Result<T>>,
{
  let origin = origin.to_str().expect("the origin path is UTF-8");
  git_ok(worktree, &["config", "remote.origin.pushurl", origin]);
  git_ok(worktree, &["config", "remote.origin.url", "/nonexistent/origin.git"]);
  let error = match run.await {
    Ok(_) => panic!("the run ended without its read failing"),
    Err(error) => error,
  };
  git_ok(worktree, &["config", "remote.origin.url", origin]);
  error
}

#[tokio::test]
#[ignore = "integration"]
async fn a_pr_merge_replaces_its_entry_when_the_head_changes() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  gated_repo(root.path(), "main");
  let work = task_clone(root.path(), "task");
  let site = land_queue::Site::new(work.clone());
  let old_head = head(&work);
  let (owner, log) = stub_owner(root.path(), &work, SESSION_REPLACEMENT);
  let key = owner.token().expect("the session id names a token");
  let mut blocker = land_queue::Claim::direct(&site, 602, &old_head);
  assert_eq!(blocker.take_turn().await.expect("the blocker takes the turn"), land_queue::Take::Taken);

  let first_ms = 1_795_000_000_000;
  assert_eq!(
    land_queue::merge::pr_merge_gate(
      &site,
      Some(&owner),
      601,
      "synthetic/synthetic",
      false,
      &old_head,
      Some("true"),
      None,
      CADENCE,
      land_queue::QueueOrder::Timed(first_ms),
    )
    .await
    .expect("the first merge queues"),
    land_queue::merge::MergeGate::Queued
  );
  let first_view = site.read().await.expect("the first entry reads");
  let (first_name, _) = first_view.entry_of(601, &key).expect("the first entry belongs to its owner").clone();

  commit(&work, "second.txt", "second\n");
  let new_head = head(&work);
  assert_eq!(
    land_queue::merge::pr_merge_gate(
      &site,
      Some(&owner),
      601,
      "synthetic/synthetic",
      false,
      &new_head,
      Some("true"),
      None,
      CADENCE,
      land_queue::QueueOrder::Timed(first_ms + 1),
    )
    .await
    .expect("the changed head replaces the entry"),
    land_queue::merge::MergeGate::Queued
  );
  let view = site.read().await.expect("the replacement entry reads");
  let (name, beat) = view.entry_of(601, &key).expect("the replacement entry belongs to its owner");
  assert_eq!(name.order_ms, first_ms + 1, "the replacement uses the new head's enqueue time");
  assert_eq!(beat.parent, new_head, "the replacement points at the new head");
  assert_ne!(name.refname(), first_name.refname(), "the replacement has a new queue key");
  let program_log = fs::read_to_string(log).expect("the wake log reads");
  assert!(program_log.contains("trigger cancel"), "the old wake was cancelled: {program_log}");

  blocker.release().await.expect("the blocker releases the turn");
  land_queue::merge::release(&site, &key, 601).await.expect("the replacement entry is removed");
  let view = site.read().await.expect("the queue reads after release");
  assert!(view.turn.is_none() && view.entries.is_empty(), "both queue refs were released");
}

#[tokio::test]
#[ignore = "integration"]
async fn a_refused_release_keeps_its_refs_and_reports_the_failure() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  gated_repo(root.path(), "main");
  let work = task_clone(root.path(), "task");
  let site = land_queue::Site::new(work.clone());
  let sha = head(&work);
  let key = land_queue::owner_token(SESSION_REFUSED).expect("the session id names a token");
  let name = land_queue::EntryName::new(1_795_000_000_000, 701, &key);
  let mut claim = land_queue::Claim::enter(&site, &name, &sha).await.expect("the entry is created");
  assert_eq!(claim.take_turn().await.expect("the claim takes the turn"), land_queue::Take::Taken);

  let patterns = root.path().join("land-queue-leak-scan/patterns.txt");
  let mut local_patterns = fs::read_to_string(&patterns).expect("the local pattern file reads");
  local_patterns.push_str(&format!("{}\n", name.refname()));
  fs::write(&patterns, local_patterns).expect("the holder pattern is added");

  let error = claim.release().await.expect_err("the scanner refuses the release push");
  let message = format!("{error:#}");
  assert!(message.contains("could not release the landing queue refs"), "{message}");
  assert!(message.contains("pre-receive hook declined"), "{message}");
  let view = site.read().await.expect("the queue reads after the refused release");
  assert!(view.turn.is_some() && view.entry_of(701, &key).is_some(), "the refused push leaves both refs in place");
}

/// The queue fixture scans every received ref name and newly received commit message. This full cycle covers the
/// landing, queued merge, direct merge and round paths against one origin.
#[tokio::test]
#[ignore = "integration"]
async fn a_full_queue_cycle_pushes_only_text_the_leak_scan_passes() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  synthetic_queue_repo(root.path(), "main");
  let land = task_clone(root.path(), "task-a");
  let merge = task_clone(root.path(), "merge-work");
  let site_land = land_queue::Site::new(land.clone());
  let site_merge = land_queue::Site::new(merge.clone());
  let base = git_async(&land, &["rev-parse", "origin/main"]).await.expect("origin's main reads");
  let sha_land = head(&land);
  let sha_merge = head(&merge);
  let (owner_land, _) = stub_owner(root.path(), &land, "5e551011-6f0a-4c1d-9b2e-0a1b2c3d4e5f");
  let (owner_merge, _) = stub_owner(root.path(), &merge, "0d0e1e2a-7b3c-4d4e-8f5a-6b7c8d9e0f1a");
  let ms = 1_795_000_000_000;

  // The land path: the entry joins the queue under the session's token, which takes the turn.
  let land_name = land_queue::EntryName::new(ms, 101, &owner_land.token().expect("the session names a token"));
  let mut land_claim =
    land_queue::Claim::enter_or_resume(&site_land, &land_name, &sha_land).await.expect("the land path enqueues");
  assert_eq!(land_claim.take_turn().await.expect("the turn is taken"), land_queue::Take::Taken);

  // The pr-merge path queues behind the held turn, and its wake carries no session id.
  let gate = land_queue::merge::pr_merge_gate(
    &site_merge,
    Some(&owner_merge),
    104,
    "synthetic/synthetic",
    false,
    &sha_merge,
    Some("true"),
    None,
    CADENCE,
    land_queue::QueueOrder::Timed(ms + 1),
  )
  .await
  .expect("the merge gate queues");
  assert_eq!(gate, land_queue::merge::MergeGate::Queued, "the held turn queues the merge");

  // The landing beats, publishes main with its turn and entry removed, and the queued merge runs from the turn.
  assert_eq!(land_claim.beat(&sha_land).await.expect("the heartbeat pushes"), land_queue::Pushed::Done);
  let publish = land_claim.publish_changes("refs/heads/main", &base, &sha_land);
  assert_eq!(site_land.push(&publish, &[]).await.expect("the publish pushes"), land_queue::Pushed::Done);
  land_claim.landed();
  let merged = land_queue::merge::run_pr_merge_queued(
    &site_merge,
    &owner_merge,
    "synthetic/synthetic",
    104,
    "true",
    ReadyDraftState,
    CADENCE,
    Duration::from_secs(30),
  )
  .await
  .expect("the queued merge runs");
  assert_eq!(merged, 0, "the queued merge exits 0");

  // A free queue merges directly, and a round acquires and releases under its launch id.
  let direct = land_queue::merge::pr_merge_gate(
    &site_merge,
    Some(&owner_merge),
    105,
    "synthetic/synthetic",
    false,
    &sha_merge,
    Some("true"),
    None,
    CADENCE,
    land_queue::QueueOrder::Timed(1),
  )
  .await
  .expect("the direct merge runs");
  assert_eq!(direct, land_queue::merge::MergeGate::Ran(0));
  let round = land_queue::merge::acquire(
    &site_merge,
    "20261127T083000Z-12345-23456",
    106,
    &sha_merge,
    land_queue::QueueOrder::Timed(ms),
    Duration::from_secs(60),
    CADENCE,
  )
  .await
  .expect("the round acquires the turn");
  assert_eq!(round, land_queue::merge::Acquired::Held);
  land_queue::merge::release(&site_merge, "20261127T083000Z-12345-23456", 106).await.expect("the round releases");

  assert!(site_land.read().await.expect("the queue reads").turn.is_none(), "the cycle released the turn");
  let main = git_async(&land, &["ls-remote", "origin", "refs/heads/main"]).await.expect("main reads");
  assert!(main.starts_with(&sha_land), "the landing published main: {main}");
}

#[tokio::test]
#[ignore = "integration"]
async fn main_that_keeps_moving_past_five_rounds_releases_the_turn() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  gated_repo(root.path(), "main");
  let work = task_clone(root.path(), "task");
  let remote_work = task_clone(root.path(), "remote-work");
  let home = root.path().join("home");
  fs::create_dir_all(&home).expect("the home is created");
  let ctx = venue(&work, "task", SESSION_H);
  let sha = head(&work);
  write_landing_record(&ctx.session_dir, &queue_record(701, &sha)).expect("the landing record is written");
  let remote = QueueRemote::new(&remote_work);
  // Main moves before every write of main, so every round's leased main push is refused.
  install_main_mover(&work, &remote_work, &root.path().join("moved.log"), None);
  let error = match queued_landing(&ctx, &RuntimeHooks::new(), &home, &sha, &remote, CADENCE).await {
    Ok(_) => panic!("the landing gives up after five rounds"),
    Err(error) => error,
  };
  assert!(format!("{error:#}").contains("kept moving past 5"), "{error:#}");
  let view = land_queue::Site::new(work.clone()).read().await.expect("the queue reads");
  assert!(view.turn.is_none() && view.entries.is_empty(), "the give-up released the turn and the entry");
}

/// The session of the verdict tests, whose one head `queued_task` makes.
const SESSION_VERDICT: &str = "00000000-0000-4000-8000-000000000019";

/// The tip of origin's main, read after a fetch.
async fn main_tip(repo: &Path) -> String {
  assert!(git::git_stdout(repo, &["fetch", "-q", "origin", "main"], GIT_WRITE_TIMEOUT, "git fetch").await.0);
  git_async(repo, &["rev-parse", "origin/main"]).await.expect("the main tip reads")
}

/// A failing run of `name` on `event`. `remote.fails` names the tests it failed.
fn red(name: &str, event: &str) -> ObservedRun {
  synthetic_run(name, event, Some("failure"))
}

/// The landing of the head that `queued_task` made, against a scripted `remote`.
async fn land_scripted(home: &Path, ctx: &TaskLanding, sha: &str, remote: &QueueRemote) -> LandingRecord {
  landed_record(queued_landing(ctx, &RuntimeHooks::new(), home, sha, remote, CADENCE).await, "the head")
}

/// The new failures of a record, named as `(check, test)` pairs.
async fn new_failure_names(
  remote: &QueueRemote,
  ctx: &TaskLanding,
  record: &LandingRecord,
) -> Vec<(String, Option<String>)> {
  let mut names: Vec<(String, Option<String>)> = post_merge::record_verdict(remote, ctx, record)
    .await
    .expect("the record reads back")
    .new
    .into_iter()
    .map(|failure| (failure.check, failure.test))
    .collect();
  names.sort();
  names
}

fn named(check: &str, test: Option<&str>) -> (String, Option<String>) {
  (check.to_string(), test.map(str::to_string))
}

/// A red `rust-test` on the head and on its parent, failing the same test: the failure is inherited and the head lands,
/// with its red row listed in the record.
#[tokio::test]
#[ignore = "integration"]
async fn a_failure_the_parent_also_had_under_the_same_name_is_inherited() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, ctx, sha, base, work) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let failing = red("rust-test", "push");
  remote.fails(&base, &failing, &["land::tests::breaks"]);
  remote.script(&base, vec![synthetic_runs(std::slice::from_ref(&failing))]);
  remote.fails(&sha, &failing, &["land::tests::breaks"]);
  remote.script(&sha, vec![synthetic_runs(std::slice::from_ref(&failing))]);
  let record = land_scripted(&home, &ctx, &sha, &remote).await;
  assert_eq!(record.state, STATE_LANDED, "the same test failed on the parent");
  assert!(record.checks.iter().any(|row| row.name == "rust-test" && row.conclusion.as_deref() == Some("failure")));
  assert!(new_failure_names(&remote, &ctx, &record).await.is_empty());
  assert_eq!(main_tip(&work).await, sha, "the head is main's tip");
}

/// The parent failed `old`, so only the head's `new` is new, and the readback lists that one test.
#[tokio::test]
#[ignore = "integration"]
async fn only_the_failing_tests_the_parent_lacks_are_new() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, ctx, sha, base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let failing = red("rust-test", "push");
  remote.fails(&base, &failing, &["old"]);
  remote.script(&base, vec![synthetic_runs(std::slice::from_ref(&failing))]);
  remote.fails(&sha, &failing, &["old", "new"]);
  remote.script(&sha, vec![synthetic_runs(std::slice::from_ref(&failing))]);
  let record = land_scripted(&home, &ctx, &sha, &remote).await;
  assert_eq!(record.state, STATE_CI_FAILED);
  assert!(record.pushed_at.is_some(), "the head is written before its CI is read");
  assert_eq!(new_failure_names(&remote, &ctx, &record).await, [named("rust-test", Some("new"))]);
}

/// A red check that names no test is new on the head, even when the parent is red too: nothing on the parent names a
/// test to inherit.
#[tokio::test]
#[ignore = "integration"]
async fn a_red_check_without_test_names_is_new_even_when_the_parent_is_red_too() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, ctx, sha, base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let failing = red("rust-test", "push");
  remote.script(&base, vec![synthetic_runs(std::slice::from_ref(&failing))]);
  remote.script(&sha, vec![synthetic_runs(std::slice::from_ref(&failing))]);
  let record = land_scripted(&home, &ctx, &sha, &remote).await;
  assert_eq!(record.state, STATE_CI_FAILED);
  assert_eq!(new_failure_names(&remote, &ctx, &record).await, [named("rust-test", None)]);
}

/// A parent whose red run names no tests makes its failures unknown, so every failure of the head is new.
#[tokio::test]
#[ignore = "integration"]
async fn a_parent_red_without_test_names_leaves_every_head_failure_new() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, ctx, sha, base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let failing = red("rust-test", "push");
  remote.script(&base, vec![synthetic_runs(std::slice::from_ref(&failing))]);
  remote.fails(&sha, &failing, &["x"]);
  remote.script(&sha, vec![synthetic_runs(std::slice::from_ref(&failing))]);
  let record = land_scripted(&home, &ctx, &sha, &remote).await;
  assert_eq!(record.state, STATE_CI_FAILED);
  assert_eq!(new_failure_names(&remote, &ctx, &record).await, [named("rust-test", Some("x"))]);
}

/// A check with no report that fails on the head, with a green parent, is one new failure with no test name.
#[tokio::test]
#[ignore = "integration"]
async fn a_failed_check_without_a_report_is_one_new_failure() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, ctx, sha, _, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  remote.script(&sha, vec![synthetic_runs(std::slice::from_ref(&red("rust-test", "push")))]);
  let record = land_scripted(&home, &ctx, &sha, &remote).await;
  assert_eq!(record.state, STATE_CI_FAILED);
  assert_eq!(new_failure_names(&remote, &ctx, &record).await, [named("rust-test", None)]);
}

/// A parent with no run of the failing check inherits nothing from it.
#[tokio::test]
#[ignore = "integration"]
async fn a_parent_without_a_run_of_the_check_inherits_nothing() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, ctx, sha, base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let lint_only: Vec<ObservedRun> = synthetic_runs(&[]).into_iter().filter(|run| run.name == "Lint").collect();
  remote.script(&base, vec![lint_only]);
  let failing = red("rust-test", "push");
  remote.fails(&sha, &failing, &["x"]);
  remote.script(&sha, vec![synthetic_runs(std::slice::from_ref(&failing))]);
  let record = land_scripted(&home, &ctx, &sha, &remote).await;
  assert_eq!(record.state, STATE_CI_FAILED);
  assert_eq!(new_failure_names(&remote, &ctx, &record).await, [named("rust-test", Some("x"))]);
}

/// The landing waits for each red run to conclude: `Lint` is red while `rust-test` still runs, so the verdict holds
/// until both are done, and both are listed.
#[tokio::test]
#[ignore = "integration"]
async fn the_verdict_waits_for_every_required_run_to_conclude() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, ctx, sha, _, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let lint_red = red("Lint", "push");
  let first = synthetic_runs(&[lint_red.clone(), synthetic_run("rust-test", "push", None)]);
  let rust_red = red("rust-test", "push");
  remote.fails(&sha, &rust_red, &["x"]);
  let second = synthetic_runs(&[lint_red.clone(), rust_red.clone()]);
  remote.script(&sha, vec![first, second]);
  let record = land_scripted(&home, &ctx, &sha, &remote).await;
  assert_eq!(record.state, STATE_CI_FAILED);
  let rows: Vec<&str> = record
    .checks
    .iter()
    .filter(|row| row.conclusion.as_deref() == Some("failure"))
    .map(|row| row.name.as_str())
    .collect();
  assert_eq!(rows.len(), 2, "both red rows are listed: {rows:?}");
  assert!(remote.reads_of(&sha) >= 2, "the head was read until both settled");
  assert_eq!(new_failure_names(&remote, &ctx, &record).await, [named("Lint", None), named("rust-test", Some("x"))]);
}

/// A parent still running holds the record until it settles: the head's record waits, and lands once the parent's
/// CI is green.
#[tokio::test]
#[ignore = "integration"]
async fn a_running_parent_is_waited_for_before_the_record_settles() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, ctx, sha, base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  remote.script(&base, vec![synthetic_runs(&[synthetic_run("rust-test", "push", None)])]);
  let registry = RuntimeHooks::new();
  let land = queued_landing(&ctx, &registry, &home, &sha, &remote, CADENCE);
  // The parent settles once the head's observation has read it while it still runs.
  let settle = async {
    while remote.reads_of(&base) == 0 {
      tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    remote.script(&base, vec![synthetic_runs(&[])]);
  };
  let (end, ()) = tokio::time::timeout(Duration::from_secs(60), async { tokio::join!(land, settle) })
    .await
    .expect("the parent settles and the head's record follows");
  assert_eq!(landed_record(end, "the head").state, STATE_LANDED);
  assert!(remote.reads_of(&base) > 1, "the parent was read until it settled");
}

/// A green head passes the gate while its parent's run still runs: the gate reads main's tip without waiting for it.
#[tokio::test]
#[ignore = "integration"]
async fn a_green_head_passes_the_gate_while_its_parent_still_runs() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_home, ctx, sha, base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  remote.script(&base, vec![synthetic_runs(&[synthetic_run("rust-test", "push", None)])]);
  let since = now_rfc3339();
  let watch = main_verdict::Watch { since: &since, cadence: CADENCE, limit_secs: 600 };
  let gate = tokio::time::timeout(Duration::from_secs(60), head_gate::await_head(&remote, &ctx, &sha, watch))
    .await
    .expect("the gate does not wait for the parent's run")
    .expect("the gate reads the head");
  assert!(matches!(gate, head_gate::HeadGate::Clear { .. }), "a green head passes the gate");
}

/// A head whose failure the newest concluded main commit also has passes the gate while main's tip still runs: the gate
/// compares with the concluded commit and does not wait for the tip.
#[tokio::test]
#[ignore = "integration"]
async fn a_failure_of_the_newest_concluded_main_commit_passes_while_the_tip_runs() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_home, ctx, sha, base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let failing_main = red("rust-test", "push");
  remote.fails(&base, &failing_main, &["x"]);
  remote.script(&base, vec![synthetic_runs(std::slice::from_ref(&failing_main))]);
  let tip = advance_main(&outside).await;
  remote.script(&tip, vec![pending_runs()]);
  let failing_head = red("rust-test", "pull_request");
  remote.fails(&sha, &failing_head, &["x"]);
  remote.script(&sha, vec![synthetic_runs(std::slice::from_ref(&failing_head))]);
  let since = now_rfc3339();
  let watch = main_verdict::Watch { since: &since, cadence: CADENCE, limit_secs: 600 };
  let gate = tokio::time::timeout(Duration::from_secs(60), head_gate::await_head(&remote, &ctx, &sha, watch))
    .await
    .expect("the gate does not wait for main's tip")
    .expect("the gate reads the head");
  assert!(matches!(gate, head_gate::HeadGate::Clear { repairs: false }), "the concluded commit has the failure");
}

/// A head whose older run of a check was cancelled, and whose newer run passes, clears the gate: the cancelled run holds
/// no verdict on the head.
#[tokio::test]
#[ignore = "integration"]
async fn a_cancelled_older_run_of_a_check_does_not_hold_a_head_whose_newer_run_passes() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_home, ctx, sha, _base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let older = ObservedRun { id: 0, ..synthetic_run("rust-test", "pull_request", Some("cancelled")) };
  let mut runs = synthetic_runs(&[]);
  runs.push(older);
  remote.script(&sha, vec![runs]);
  let since = now_rfc3339();
  let watch = main_verdict::Watch { since: &since, cadence: CADENCE, limit_secs: 600 };
  let gate = head_gate::await_head(&remote, &ctx, &sha, watch).await.expect("the gate reads the head");
  assert!(matches!(gate, head_gate::HeadGate::Clear { .. }), "the newer run passes, so the head enters the queue");
}

/// The newest pull request run is unsettled when its workflow ended skipped, even if an older run passed.
#[tokio::test]
#[ignore = "integration"]
async fn a_newest_skipped_run_does_not_fall_back_to_an_older_pass() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, ctx, sha, base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let older = ObservedRun { id: 1, ..synthetic_run("rust-test", "pull_request", Some("success")) };
  let newest = ObservedRun {
    id: 2,
    run_conclusion: Some("skipped".to_string()),
    ..synthetic_run("rust-test", "pull_request", Some("success"))
  };
  let mut runs = synthetic_runs(&[]);
  runs.retain(|run| !(run.name == "rust-test" && run.event.as_deref() == Some("pull_request")));
  runs.extend([older, newest]);
  remote.script(&sha, vec![runs]);
  let record = land_scripted(&home, &ctx, &sha, &remote).await;
  assert_eq!(record.state, STATE_CI_TIMEOUT, "the newest skipped check is unsettled");
  let error = record.error.as_deref().unwrap_or_default();
  assert!(error.contains("rust-test (pull_request) skipped"), "the result names the check: {error}");
  assert_eq!(record.pushed_at, None, "nothing reached main");
  assert_eq!(main_tip(&outside).await, base, "main is unchanged");
  assert!(ctx.queue_site().read().await.expect("the queue reads").entries.is_empty(), "no queue entry is made");
}

/// The task's head rebased onto a main commit that moved after `head_task_verdict` made its base. Returns the context,
/// the head, the main commit the head was cut from (`concluded`), the moved tip that the head now stands on, and the clone
/// of origin's main.
async fn head_on_moved_main(root: &Path) -> (TaskLanding, String, String, String, PathBuf) {
  let (_home, ctx, _sha, concluded, work) = head_task_verdict(root).await;
  let outside = task_clone(root, "outside");
  let tip = advance_main(&outside).await;
  git_ok(&work, &["fetch", "-q", "origin", "main"]);
  git_ok(&work, &["rebase", "-q", "origin/main"]);
  (ctx, head(&work), concluded, tip, outside)
}

/// A head's failure that its base commit's runs still hold waits for those runs. Once they finish with the same failure,
/// the head inherits it and the gate clears it.
#[tokio::test]
#[ignore = "integration"]
async fn a_failure_the_head_base_holds_is_inherited_once_the_base_runs_finish() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (ctx, sha, concluded, tip, outside) = head_on_moved_main(root.path()).await;
  let remote = QueueRemote::new(&outside);
  let failing_base = red("rust-test", "push");
  remote.fails(&tip, &failing_base, &["x"]);
  remote.script(&tip, vec![pending_runs(), synthetic_runs(std::slice::from_ref(&failing_base))]);
  let failing_head = red("rust-test", "pull_request");
  remote.fails(&sha, &failing_head, &["x"]);
  remote.script(&sha, vec![synthetic_runs(std::slice::from_ref(&failing_head))]);
  let since = now_rfc3339();
  let watch = main_verdict::Watch { since: &since, cadence: CADENCE, limit_secs: 600 };
  let gate = tokio::time::timeout(Duration::from_secs(60), head_gate::await_head(&remote, &ctx, &sha, watch))
    .await
    .expect("the gate waits for the base's runs, which finish")
    .expect("the gate reads the head");
  assert!(matches!(gate, head_gate::HeadGate::Clear { repairs: false }), "the base holds the failure once it finishes");
  assert_eq!(remote.reads_of(&concluded), 1, "the concluded commit is read once");
}

/// A head's failure whose base commit's runs are still pending at the bound is not judged: the result names the base, its
/// pending runs and the failure, and tells the owner to land again.
#[tokio::test]
#[ignore = "integration"]
async fn a_head_base_still_pending_at_the_bound_leaves_its_failure_unjudged() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (ctx, sha, _concluded, tip, outside) = head_on_moved_main(root.path()).await;
  let remote = QueueRemote::new(&outside);
  remote.script(&tip, vec![pending_runs()]);
  let failing_head = red("rust-test", "pull_request");
  remote.fails(&sha, &failing_head, &["x"]);
  remote.script(&sha, vec![synthetic_runs(std::slice::from_ref(&failing_head))]);
  let since = "2000-01-01T00:00:00Z";
  let watch = main_verdict::Watch { since, cadence: CADENCE, limit_secs: 60 };
  let gate = head_gate::await_head(&remote, &ctx, &sha, watch).await.expect("the gate reads the head");
  let head_gate::HeadGate::Unsettled { not_started, named, .. } = gate else {
    panic!("a base still pending at the bound leaves the failure unjudged");
  };
  assert!(!not_started, "the base's runs started");
  assert!(named.contains(&format!("the head's base {tip}")), "the result names the base: {named}");
  assert!(named.contains("have not finished within 60 s"), "the result names the bound: {named}");
  assert!(named.contains("rust-test (x)"), "the result names the failure: {named}");
  assert!(named.contains("rust-test (push)"), "the result names the pending run: {named}");
  assert!(named.contains("Land again"), "the result tells the owner to land again: {named}");
}

/// A head's failure is left unjudged once the bound passes with no commit of main's walk concluded: the result names the
/// failure and the change stays out of the queue, with no comparison to name a new failure by. The push time lies past
/// the bound, so the wait ends at its first poll.
#[tokio::test]
#[ignore = "integration"]
async fn a_failure_is_unsettled_once_the_bound_passes_with_no_walked_main_commit_concluded() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_home, ctx, sha, _base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let mut remote = QueueRemote::new(&outside);
  remote.ci_pending = true;
  let failing_head = red("rust-test", "pull_request");
  remote.fails(&sha, &failing_head, &["x"]);
  remote.script(&sha, vec![synthetic_runs(std::slice::from_ref(&failing_head))]);
  let watch = main_verdict::Watch { since: LONG_AGO, cadence: CADENCE, limit_secs: 600 };
  let gate = head_gate::await_head(&remote, &ctx, &sha, watch).await.expect("the gate reads the head");
  let head_gate::HeadGate::Unsettled { named, .. } = gate else {
    panic!("no concluded main commit leaves the failure unjudged");
  };
  assert!(named.contains("rust-test (x)"), "the result names the failure: {named}");
  assert!(named.contains("have no comparison"), "the result says why: {named}");
}

/// A pull request's merge is judged as a queued head is: a failure main lacks refuses it, and a failure that main's newest
/// concluded commit holds passes while main's tip still runs.
#[tokio::test]
#[ignore = "integration"]
async fn a_pull_request_merge_refuses_a_new_failure_and_accepts_one_main_holds() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_home, ctx, sha, base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let failing_head = red("rust-test", "pull_request");
  remote.fails(&sha, &failing_head, &["x"]);
  remote.script(&sha, vec![synthetic_runs(std::slice::from_ref(&failing_head))]);
  let since = now_rfc3339();
  let watch = main_verdict::Watch { since: &since, cadence: CADENCE, limit_secs: 600 };
  let refused = head_gate::judge_pr_head(&remote, &ctx, &sha, watch).await.expect("the gate reads the head");
  let head_gate::PrHeadGate::Refused { new } = refused else { panic!("a failure main lacks refuses the merge") };
  let names: Vec<(String, Option<String>)> = new.into_iter().map(|failure| (failure.check, failure.test)).collect();
  assert_eq!(names, [named("rust-test", Some("x"))]);
  let failing_main = red("rust-test", "push");
  remote.fails(&base, &failing_main, &["x"]);
  remote.script(&base, vec![synthetic_runs(std::slice::from_ref(&failing_main))]);
  let tip = advance_main(&outside).await;
  remote.script(&tip, vec![pending_runs()]);
  let accepted = head_gate::judge_pr_head(&remote, &ctx, &sha, watch).await.expect("the gate reads the head");
  assert!(
    matches!(accepted, head_gate::PrHeadGate::Clear { repairs: false }),
    "main holds the failure while its tip runs"
  );
}

/// A green head whose checks pass a check that the newest concluded main commit fails repairs main: the gate says so,
/// and the queue then puts the head in front.
#[tokio::test]
#[ignore = "integration"]
async fn a_green_head_that_passes_a_check_main_fails_repairs_main() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_home, ctx, sha, base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let failing_main = red("rust-test", "push");
  remote.fails(&base, &failing_main, &["x"]);
  remote.script(&base, vec![synthetic_runs(std::slice::from_ref(&failing_main))]);
  let since = now_rfc3339();
  let watch = main_verdict::Watch { since: &since, cadence: CADENCE, limit_secs: 600 };
  let gate = head_gate::await_head(&remote, &ctx, &sha, watch).await.expect("the gate reads the head");
  assert!(matches!(gate, head_gate::HeadGate::Clear { repairs: true }), "the head repairs main's failure");
}

const SESSION_REPAIR: &str = "00000000-0000-4000-8000-000000000055";

/// A head that repairs main's failure queues behind the holder of the turn and ahead of two waiting entries, so it
/// writes first once the holder releases the turn.
#[tokio::test]
#[ignore = "integration"]
async fn a_repairing_head_queues_behind_the_holder_and_ahead_of_two_waiting_entries() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  gated_repo(root.path(), "main");
  let work = task_clone(root.path(), "task");
  let remote_work = task_clone(root.path(), "remote-work");
  let holder_work = task_clone(root.path(), "holder");
  let home = root.path().join("home");
  fs::create_dir_all(&home).expect("the home is created");
  let ctx = venue(&work, "task", SESSION_REPAIR);
  let sha = head(&work);
  write_landing_record(&ctx.session_dir, &queue_record(401, &sha)).expect("the landing record is written");
  let base = main_tip(&work).await;
  // main's newest concluded commit fails a test that the head's own green checks pass: the head repairs main.
  let remote = QueueRemote::new(&remote_work);
  let failing_main = red("rust-test", "push");
  remote.fails(&base, &failing_main, &["x"]);
  remote.script(&base, vec![synthetic_runs(std::slice::from_ref(&failing_main))]);
  // A waiter has an older CI pass time than the holder, and the other is one millisecond later.
  let holder_site = land_queue::Site::new(holder_work.clone());
  let mut holder = land_queue::Claim::enter(&holder_site, &land_queue::EntryName::new(1_000, 400, "holder"), &base)
    .await
    .expect("the holder enters the queue");
  assert_eq!(holder.take_turn().await.expect("the holder takes the turn"), land_queue::Take::Taken);
  for (order_ms, pr) in [(900, 402), (1_001, 403)] {
    land_queue::Claim::enter(&holder_site, &land_queue::EntryName::new(order_ms, pr, "waiter"), &base)
      .await
      .expect("a waiting entry enters the queue");
  }

  let site = land_queue::Site::new(work.clone());
  let owner_key = land_queue::owner_token(SESSION_REPAIR).expect("the session id names a token");
  let registry = RuntimeHooks::new();
  let mut run = Box::pin(queued_landing(&ctx, &registry, &home, &sha, &remote, CADENCE));
  wait_for_entry(&site, &owner_key, 401, &mut run).await;
  let view = site.read().await.expect("the queue reads");
  let (repairing, _) = view.entry_of(401, &owner_key).expect("the repairing head queues");
  assert!(repairing.is_front(), "the entry marks the repair's front priority");
  let order: Vec<u64> = view.entries.iter().map(|(name, _)| name.pr).collect();
  assert_eq!(order, [400, 401, 402, 403], "the repair follows the holder and precedes every waiter");

  let (released, end) = tokio::join!(holder.release(), run);
  released.expect("the holder releases the turn");
  assert_eq!(landed_record(end, "the repairing head").state, STATE_LANDED);
}

/// A head with a failure that the newest concluded main commit lacks is refused before it enters the queue: the record
/// names the failure, no entry is queued, and main stays where it was.
#[tokio::test]
#[ignore = "integration"]
async fn a_red_head_main_lacks_is_refused_before_it_queues() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, ctx, sha, base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  remote.script(&base, vec![synthetic_runs(&[])]);
  let failing_head = red("rust-test", "pull_request");
  remote.fails(&sha, &failing_head, &["x"]);
  remote.script(&sha, vec![synthetic_runs(std::slice::from_ref(&failing_head))]);
  let main_before = git_async(&outside, &["ls-remote", "origin", "refs/heads/main"]).await.expect("main reads");
  let record = land_scripted(&home, &ctx, &sha, &remote).await;
  assert_eq!(record.state, STATE_CI_FAILED);
  // The refusal stores its failures: main never held the head, so a read of main's tip would not name them.
  let refused: Vec<(String, Option<String>)> =
    record.new_failures.iter().flatten().map(|failure| (failure.check.clone(), failure.test.clone())).collect();
  assert_eq!(refused, [named("rust-test", Some("x"))], "the refusal names the failure: {record:?}");
  assert_eq!(record.queue_ref, None, "no entry is queued");
  let main_after = git_async(&outside, &["ls-remote", "origin", "refs/heads/main"]).await.expect("main reads");
  assert_eq!(main_after, main_before, "main is untouched");
}

/// A head whose required check never registered is `ci-not-started` once the clock passes the not-started bound, and
/// a head that never concludes is `ci-timeout` once the timeout passes. The write's time is set in the past.
#[tokio::test]
#[ignore = "integration"]
async fn a_head_with_a_missing_or_unfinished_check_is_not_started_or_timed_out_past_its_bound() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_, ctx, sha, base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let written = || LandingRecord {
    base_before: Some(base.clone()),
    pushed_at: Some("2020-01-01T00:00:00Z".to_string()),
    ..queue_record(701, &sha)
  };
  // After a merge a pull_request run is not waited for, so the check that never registers is the push run.
  let without_push: Vec<ObservedRun> = synthetic_runs(&[])
    .into_iter()
    .filter(|run| !(run.name == "rust-test" && run.event.as_deref() == Some("push")))
    .collect();
  remote.script(&sha, vec![without_push]);
  let not_started = post_merge::observe(&remote, &ctx, written(), CADENCE).await.expect("the head observes");
  assert_eq!(not_started.state, STATE_CI_NOT_STARTED);
  assert!(not_started.pushed_at.is_some(), "the record keeps its write time");
  let error = not_started.error.as_deref().unwrap_or_default();
  assert!(error.contains("rust-test (push)"), "the record names the check that never started: {error}");

  remote.script(&sha, vec![synthetic_runs(&[synthetic_run("rust-test", "push", None)])]);
  let timed_out = post_merge::observe(&remote, &ctx, written(), CADENCE).await.expect("the head observes");
  assert_eq!(timed_out.state, STATE_CI_TIMEOUT);
  let error = timed_out.error.as_deref().unwrap_or_default();
  assert!(error.contains("rust-test (push)"), "the record names the check that did not conclude: {error}");
}

/// A repeat call on the red head returns the record of the write and its new failures, pushes nothing and registers no
/// queued command. A fix commit on top then lands alone: main holds the head's commit once and the fix after it.
#[tokio::test]
#[ignore = "integration"]
async fn a_repeat_call_on_a_red_head_reads_back_its_failures_and_a_fix_lands_alone() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, ctx, sha, _, work) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let failing = red("rust-test", "push");
  remote.fails(&sha, &failing, &["land::tests::breaks"]);
  remote.script(&sha, vec![synthetic_runs(std::slice::from_ref(&failing))]);
  let red_record = land_scripted(&home, &ctx, &sha, &remote).await;
  assert_eq!(red_record.state, STATE_CI_FAILED);
  let tip = main_tip(&work).await;

  let repeated = land_in(&ctx, &RuntimeHooks::new(), &home, &LandOptions::default(), &remote)
    .await
    .expect("the repeat call returns");
  assert_eq!(repeated.state, STATE_CI_FAILED);
  assert_eq!(repeated.pushed_at, red_record.pushed_at, "the write time is kept");
  assert_eq!(
    repeated.new_failures.as_ref().map(|failures| failures.len()),
    Some(1),
    "the readback lists the new failure: {repeated:?}"
  );
  assert_eq!(main_tip(&work).await, tip, "the repeat call pushes nothing");

  commit(&work, "fix.txt", "fix\n");
  let fix = head(&work);
  // The queued landing cuts its worktree from the repository, which holds the task's commits only once fetched.
  git_ok(&work, &["push", "-q", "origin", "task"]);
  git_ok(&root.path().join("repo"), &["fetch", "-q", "origin", "task"]);
  write_landing_record(&ctx.session_dir, &queue_record(701, &fix)).expect("the fix's landing record is written");
  let fixed = land_scripted(&home, &ctx, &fix, &remote).await;
  assert_eq!(fixed.state, STATE_LANDED);
  assert_eq!(main_tip(&work).await, fix, "the fix is main's tip");
  let subjects = main_subjects(&work).await;
  assert_eq!(subjects.iter().filter(|subject| *subject == "task.txt").count(), 1, "the head lands once: {subjects:?}");
  assert_eq!(subjects.iter().filter(|subject| *subject == "fix.txt").count(), 1, "the fix lands once: {subjects:?}");
}

/// A repeat call on a head that main holds after its CI timed out reads that CI again, and lands the record once its
/// checks went green. It pushes nothing: a second write would name the head as its own parent, and every failure of
/// the head would then read as inherited.
#[tokio::test]
#[ignore = "integration"]
async fn a_repeat_call_re_reads_a_stored_timeout_that_main_holds_and_lands_it_when_green() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, ctx, sha, base, work) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  assert_eq!(land_scripted(&home, &ctx, &sha, &remote).await.state, STATE_LANDED);
  let timed_out = LandingRecord {
    state: STATE_CI_TIMEOUT.to_string(),
    base_before: Some(base),
    pushed_at: Some(now_rfc3339()),
    ..queue_record(701, &sha)
  };
  write_landing_record(&ctx.session_dir, &timed_out).expect("the record is written");
  let tip = main_tip(&work).await;

  let repeated = land_in(&ctx, &RuntimeHooks::new(), &home, &LandOptions::default(), &remote)
    .await
    .expect("the repeat call returns");
  assert_eq!(repeated.state, STATE_LANDED, "the checks of main went green: {:?}", repeated.error);
  assert_eq!(repeated.pushed_at, timed_out.pushed_at, "the write time is kept");
  assert_eq!(main_tip(&work).await, tip, "the repeat call pushes nothing");
}

/// The record of a write that reached main and whose observation ended without a verdict, with no queued command left to
/// observe it. `base` is the main tip the write replaced. The write pushed `sha`, so the record names it.
fn unobserved_write(sha: &str, base: &str) -> LandingRecord {
  LandingRecord { base_before: Some(base.to_string()), pushed_at: Some(now_rfc3339()), ..queue_record(701, sha) }
}

/// A write that main holds, whose observation ended without a verdict, is judged when its record is read again: the
/// record becomes `landed`, and the repeat call returns it with no body arguments. This is the sequence of task 3af1b3ad:
/// the queued command printed `landed` and then ended, the record stayed `waiting` with `pushed_at` set, and the repeat
/// call started a new landing that needed PR body fields.
#[tokio::test]
#[ignore = "integration"]
async fn a_repeat_call_judges_a_write_that_main_holds_and_no_command_observes() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, ctx, sha, base, work) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  assert_eq!(land_scripted(&home, &ctx, &sha, &remote).await.state, STATE_LANDED);
  write_landing_record(&ctx.session_dir, &unobserved_write(&sha, &base)).expect("the record is written");
  let tip = main_tip(&work).await;

  let read = land_in(&ctx, &RuntimeHooks::new(), &home, &LandOptions::default(), &remote)
    .await
    .expect("the repeat call returns");
  assert_eq!(read.state, STATE_LANDED, "main holds the commit and its CI is green: {read:?}");
  let stored = read_landing_record(&ctx.session_dir).expect("the record reads").expect("the record is written");
  assert_eq!(stored.state, STATE_LANDED, "the stored record agrees with main");
  assert_eq!(main_tip(&work).await, tip, "the repeat call pushes nothing");
}

/// The same write, whose main CI has a red run that names a failing test: the judgment is `ci-failed` with that failure,
/// which the fix round answers, and the stored record stays free of the new failures.
#[tokio::test]
#[ignore = "integration"]
async fn a_repeat_call_judges_an_unobserved_write_whose_main_run_failed_to_ci_failed() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, ctx, sha, base, _work) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let failing = red("rust-test", "push");
  remote.fails(&sha, &failing, &["land::tests::breaks"]);
  remote.script(&sha, vec![synthetic_runs(std::slice::from_ref(&failing))]);
  assert_eq!(land_scripted(&home, &ctx, &sha, &remote).await.state, STATE_CI_FAILED);
  write_landing_record(&ctx.session_dir, &unobserved_write(&sha, &base)).expect("the record is written");

  let read = land_in(&ctx, &RuntimeHooks::new(), &home, &LandOptions::default(), &remote)
    .await
    .expect("the repeat call returns");
  assert_eq!(read.state, STATE_CI_FAILED, "the write is on main and its CI is red: {read:?}");
  assert_eq!(read.new_failures.as_ref().map(Vec::len), Some(1), "the failure is named: {read:?}");
  let stored = read_landing_record(&ctx.session_dir).expect("the record reads").expect("the record is written");
  assert_eq!(stored.state, STATE_CI_FAILED);
  assert_eq!(stored.new_failures, None, "the new failures are read back, not stored");
}

/// The delivery check of a `ci-failed` landing that main holds refuses the delivery with the new failure's name. The
/// refusal does not say the commit is not landed: the commit is on main, and its CI red is why it is not delivered.
#[tokio::test]
#[ignore = "integration"]
async fn a_delivery_check_of_a_ci_failed_landing_on_main_names_its_new_failure() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, ctx, sha, base, _work) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let failing = red("rust-test", "push");
  remote.fails(&sha, &failing, &["land::tests::breaks"]);
  remote.script(&sha, vec![synthetic_runs(std::slice::from_ref(&failing))]);
  assert_eq!(land_scripted(&home, &ctx, &sha, &remote).await.state, STATE_CI_FAILED);
  write_landing_record(&ctx.session_dir, &unobserved_write(&sha, &base)).expect("the record is written");
  let read = land_in(&ctx, &RuntimeHooks::new(), &home, &LandOptions::default(), &remote)
    .await
    .expect("the repeat call returns");
  assert_eq!(read.state, STATE_CI_FAILED, "the write is on main and its CI is red: {read:?}");

  let delivery = delivery::check(&remote, Some(&ctx), &ctx.repo_path, &ctx.base_branch, Some(&read), &sha)
    .await
    .expect("the delivery check reads");
  let delivery::Delivery::Refused { reason } = delivery else {
    panic!("a new failure still red on main refuses the delivery");
  };
  assert!(reason.starts_with("its CI reports new failures still red on "), "{reason}");
  assert!(reason.contains("land::tests::breaks"), "{reason}");
  assert!(!reason.contains("not landed") && !reason.contains("landed without"), "{reason}");
}

/// A `landed` record whose commit main does not hold is not landed: the record is settled as `landing-error` and says that
/// main lacks the commit. A repeat call reports it so, instead of returning `landed` from the record's name alone.
#[tokio::test]
#[ignore = "integration"]
async fn a_landed_record_naming_a_commit_main_does_not_hold_is_settled_as_a_landing_error() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, ctx, sha, base, _work) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let claimed = LandingRecord { state: STATE_LANDED.to_string(), ..unobserved_write(&sha, &base) };
  write_landing_record(&ctx.session_dir, &claimed).expect("the record is written");

  let read = land_in(&ctx, &RuntimeHooks::new(), &home, &LandOptions::default(), &remote)
    .await
    .expect("the repeat call returns");
  assert_eq!(read.state, STATE_LANDING_ERROR, "the head is not on main: {read:?}");
  let cause = read.error.clone().unwrap_or_default();
  assert!(cause.contains("does not hold it"), "the record names the cause: {cause}");
  let stored = read_landing_record(&ctx.session_dir).expect("the record reads").expect("the record is written");
  assert_eq!(stored.state, STATE_LANDING_ERROR, "the stored record agrees with main");
}

/// A CI record, and a write that no command observes, that name a commit main does not hold are settled as a landing
/// error too. Each is a claim that the commit reached main, so a repeat call must not return it as the landing's state.
#[tokio::test]
#[ignore = "integration"]
async fn a_repeat_call_settles_a_claimed_landing_that_main_does_not_hold_as_a_landing_error() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, ctx, sha, base, _work) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let claims = [
    LandingRecord { state: STATE_CI_FAILED.to_string(), ..unobserved_write(&sha, &base) },
    unobserved_write(&sha, &base),
  ];
  for claimed in claims {
    write_landing_record(&ctx.session_dir, &claimed).expect("the record is written");
    let read = land_in(&ctx, &RuntimeHooks::new(), &home, &LandOptions::default(), &remote)
      .await
      .expect("the repeat call returns");
    assert_eq!(
      read.state, STATE_LANDING_ERROR,
      "the head is not on main, so {} is no landing: {read:?}",
      claimed.state
    );
    let cause = read.error.clone().unwrap_or_default();
    assert!(cause.contains("does not hold it"), "the record names the cause: {cause}");
    let stored = read_landing_record(&ctx.session_dir).expect("the record reads").expect("the record is written");
    assert_eq!(stored.state, STATE_LANDING_ERROR, "the stored record agrees with main");
  }
}

/// A `landing-error` after a write, whose observation failed, is judged again when it is read: main holds the commit,
/// and the verdict now readable is `landed`. The record does not stay an error once its CI can be read.
#[tokio::test]
#[ignore = "integration"]
async fn a_landing_error_after_its_write_is_judged_again_when_the_record_is_read() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, ctx, sha, base, work) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  assert_eq!(land_scripted(&home, &ctx, &sha, &remote).await.state, STATE_LANDED);
  let failed = LandingRecord {
    state: STATE_LANDING_ERROR.to_string(),
    error: Some("the observation failed".to_string()),
    ..unobserved_write(&sha, &base)
  };
  write_landing_record(&ctx.session_dir, &failed).expect("the record is written");
  let tip = main_tip(&work).await;

  let read = land_in(&ctx, &RuntimeHooks::new(), &home, &LandOptions::default(), &remote)
    .await
    .expect("the repeat call returns");
  assert_eq!(read.state, STATE_LANDED, "main holds the commit and its CI is green: {read:?}");
  assert_eq!(read.error, None, "the judgment replaces the old cause");
  assert_eq!(main_tip(&work).await, tip, "the repeat call pushes nothing");
}

/// A landing past the last allowed fix round is refused before it pushes, whatever state the chain's last write ended
/// in.
#[tokio::test]
#[ignore = "integration"]
async fn a_landing_past_the_last_fix_round_is_refused_before_it_pushes() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, ctx, sha, base, work) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let last_write = LandingRecord {
    state: STATE_CI_TIMEOUT.to_string(),
    base_before: Some(base),
    pushed_at: Some(now_rfc3339()),
    fix_rounds: MAX_FIX_ROUNDS,
    prior_write: None,
    ..queue_record(701, &sha)
  };
  write_landing_record(&ctx.session_dir, &last_write).expect("the record is written");
  commit(&work, "fix.txt", "fix\n");
  let tip = main_tip(&work).await;

  let refused = land_in(&ctx, &RuntimeHooks::new(), &home, &LandOptions::default(), &remote).await;
  let message = format!("{:#}", refused.expect_err("the fix past the last round is refused"));
  assert!(message.contains("next fix is refused"), "{message}");
  assert_eq!(main_tip(&work).await, tip, "nothing is pushed");
}

/// The waiting record that `land` writes for the fix round `sha` after `prev`: the round count and the chain's previous
/// write come from `chain_after`, as `land_in` computes them.
fn fix_round_record(prev: &LandingRecord, sha: &str) -> LandingRecord {
  let (fix_rounds, prior_write) = chain_after(Some(prev)).expect("the chain takes another fix round");
  LandingRecord { sha: sha.to_string(), fix_rounds, prior_write, ..queue_record(701, sha) }
}

/// A fix round whose base is the chain's previous write, and which still fails the test that write failed, is not
/// landed. Its failure is new, so each round ends `ci-failed` with the round count advanced, and the fix past the last
/// round is refused before it pushes.
#[tokio::test]
#[ignore = "integration"]
async fn a_fix_round_that_still_fails_the_test_its_base_failed_is_not_landed_and_reaches_the_cap() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, work, first) = queued_task(root.path(), SESSION_FIX_ROUNDS).await;
  let ctx = TaskLanding::load(&home, SESSION_FIX_ROUNDS, &test_config(&home)).await.expect("the task session loads");
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let failing = red("rust-test", "push");
  remote.fails(&first, &failing, &["land::tests::breaks"]);
  remote.script(&first, vec![synthetic_runs(std::slice::from_ref(&failing))]);
  let mut record = land_scripted(&home, &ctx, &first, &remote).await;
  assert_eq!(record.state, STATE_CI_FAILED, "the first write fails the test");

  for round in 1..=MAX_FIX_ROUNDS {
    commit(&work, &format!("fix{round}.txt"), "fix\n");
    let fix = head(&work);
    git_ok(&work, &["push", "-q", "origin", "task"]);
    git_ok(&root.path().join("repo"), &["fetch", "-q", "origin", "task"]);
    write_landing_record(&ctx.session_dir, &fix_round_record(&record, &fix)).expect("the round's record is written");
    remote.fails(&fix, &failing, &["land::tests::breaks"]);
    remote.script(&fix, vec![synthetic_runs(std::slice::from_ref(&failing))]);
    record = land_scripted(&home, &ctx, &fix, &remote).await;
    assert_eq!(record.state, STATE_CI_FAILED, "fix round {round} still fails the test, so it is not landed");
    assert_eq!(record.fix_rounds, round, "the round counter advances");
    assert_eq!(
      new_failure_names(&remote, &ctx, &record).await,
      [named("rust-test", Some("land::tests::breaks"))],
      "the failure of the round is new"
    );
  }

  commit(&work, "late.txt", "late\n");
  let tip = main_tip(&work).await;
  let refused = land_in(&ctx, &RuntimeHooks::new(), &home, &LandOptions::default(), &remote).await;
  let message = format!("{:#}", refused.expect_err("the fix past the last round is refused"));
  assert!(message.contains("next fix is refused"), "{message}");
  assert_eq!(main_tip(&work).await, tip, "nothing is pushed");
}

const SESSION_CONFLICT_DIRECT: &str = "00000000-0000-4000-8000-000000000055";
const SESSION_CONFLICT_QUEUED: &str = "00000000-0000-4000-8000-000000000056";
const SESSION_CONFLICT_LIMIT: &str = "00000000-0000-4000-8000-000000000057";
const SESSION_CONFLICT_BASE: &str = "00000000-0000-4000-8000-000000000058";
const SESSION_FINAL_STEP: &str = "00000000-0000-4000-8000-000000000069";
const SESSION_FINAL_STEP_REPEAT: &str = "00000000-0000-4000-8000-000000000074";
const SESSION_FINAL_STEP_EXTRA: &str = "00000000-0000-4000-8000-000000000075";
const SESSION_FINAL_APPROVED: &str = "00000000-0000-4000-8000-000000000078";

/// A queued task whose one commit also rewrites `tracked.txt`, the file that `move_origin_main` moves on origin, so the
/// task and main conflict on it once main moves.
async fn conflicting_task(root: &Path, session_id: &str) -> (PathBuf, PathBuf, String) {
  queued_task_changed(root, session_id, |work| {
    fs::write(work.join("tracked.txt"), "task side\n").expect("the file is written");
    git_ok(work, &["commit", "-q", "--amend", "-a", "--no-edit"]);
  })
  .await
}

/// Resolves a conflict the way a fix round does: the task's one commit is rebuilt on origin's moved main with `file`
/// set to `content`, and the branch is pushed. Returns the new head.
fn resolve_conflict(work: &Path, file: &str, content: &str) -> String {
  git_ok(work, &["fetch", "-q", "origin", "main"]);
  git_ok(work, &["reset", "-q", "--hard", "origin/main"]);
  fs::write(work.join(file), content).expect("the resolved file is written");
  commit(work, "task.txt", "task\n");
  git_ok(work, &["push", "-q", "--force", "origin", "task"]);
  head(work)
}

/// A rebase conflict on the direct path records the conflicting file and the base commit, and pushes nothing. The
/// task's review run resolves the file as a fix round, and the round lands.
#[tokio::test]
#[ignore = "integration"]
async fn a_direct_rebase_conflict_names_its_file_and_the_fix_round_lands_once_resolved() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, work, _) = conflicting_task(root.path(), SESSION_CONFLICT_DIRECT).await;
  let ctx =
    TaskLanding::load(&home, SESSION_CONFLICT_DIRECT, &test_config(&home)).await.expect("the task session loads");
  move_origin_main(root.path(), "mover", "tracked.txt", "main side\n");
  let base = main_tip(&work).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);

  let conflict = land_in(&ctx, &RuntimeHooks::new(), &home, &LandOptions::default(), &remote)
    .await
    .expect("the conflict is recorded");
  assert_eq!(conflict.state, STATE_REBASE_CONFLICT, "{conflict:?}");
  let cause = conflict.error.clone().expect("the record names the conflict");
  assert!(cause.contains("tracked.txt") && cause.contains(&base), "{cause}");
  let stored = read_landing_record(&ctx.session_dir).expect("the record reads").expect("the record is written");
  assert_eq!(stored, conflict, "landing.json holds the conflict");
  assert_eq!(main_tip(&work).await, base, "nothing is pushed");

  let fix = resolve_conflict(&work, "tracked.txt", "resolved\n");
  git_ok(&root.path().join("repo"), &["fetch", "-q", "origin", "task"]);
  write_landing_record(&ctx.session_dir, &fix_round_record(&conflict, &fix)).expect("the round's record is written");
  remote.script(&fix, vec![synthetic_runs(&[])]);
  let landed = land_scripted(&home, &ctx, &fix, &remote).await;
  assert_eq!(landed.state, STATE_LANDED, "the resolved fix round lands: {landed:?}");
  assert_eq!(landed.fix_rounds, 1, "the conflict opened the round");
  assert_eq!(main_tip(&work).await, fix, "the resolved head is main's tip");
}

/// A rebase conflict on the queued path releases the queue place, records the conflicting file and the base commit, and
/// pushes nothing. The task's review run resolves the file as a fix round, and the round lands.
#[tokio::test]
#[ignore = "integration"]
async fn a_queued_rebase_conflict_releases_the_queue_place_and_the_fix_round_lands_once_resolved() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, work, sha) = conflicting_task(root.path(), SESSION_CONFLICT_QUEUED).await;
  let ctx =
    TaskLanding::load(&home, SESSION_CONFLICT_QUEUED, &test_config(&home)).await.expect("the task session loads");
  move_origin_main(root.path(), "mover", "tracked.txt", "main side\n");
  let base = main_tip(&work).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);

  let conflict = land_scripted(&home, &ctx, &sha, &remote).await;
  assert_eq!(conflict.state, STATE_REBASE_CONFLICT, "{conflict:?}");
  let cause = conflict.error.clone().expect("the record names the conflict");
  assert!(cause.contains("tracked.txt") && cause.contains(&base), "{cause}");
  assert_eq!(main_tip(&work).await, base, "nothing is pushed");
  let view = land_queue::Site::new(work.clone()).read().await.expect("the queue reads");
  assert!(view.turn.is_none() && view.entries.is_empty(), "the conflict releases the queue place");

  let fix = resolve_conflict(&work, "tracked.txt", "resolved\n");
  git_ok(&root.path().join("repo"), &["fetch", "-q", "origin", "task"]);
  write_landing_record(&ctx.session_dir, &fix_round_record(&conflict, &fix)).expect("the round's record is written");
  remote.script(&fix, vec![synthetic_runs(&[])]);
  let landed = land_scripted(&home, &ctx, &fix, &remote).await;
  assert_eq!(landed.state, STATE_LANDED, "the resolved fix round lands: {landed:?}");
  assert_eq!(landed.fix_rounds, 1, "the conflict opened the round");
  assert_eq!(main_tip(&work).await, fix, "the resolved head is main's tip");
}

/// A rebase conflict with no fix round left takes the chain's final step: the record is `rebase-conflict` at the last
/// round with the flag set, names its file, and pushes nothing.
#[tokio::test]
#[ignore = "integration"]
async fn a_rebase_conflict_past_the_last_fix_round_takes_the_final_step_and_names_its_file() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, work, sha) = conflicting_task(root.path(), SESSION_CONFLICT_LIMIT).await;
  let ctx =
    TaskLanding::load(&home, SESSION_CONFLICT_LIMIT, &test_config(&home)).await.expect("the task session loads");
  let spent = LandingRecord {
    state: STATE_REBASE_CONFLICT.to_string(),
    fix_rounds: MAX_FIX_ROUNDS - 1,
    ..queue_record(701, &sha)
  };
  write_landing_record(&ctx.session_dir, &spent).expect("the record is written");
  move_origin_main(root.path(), "mover", "tracked.txt", "main side\n");
  let tip = main_tip(&work).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);

  let stepped = land_in(&ctx, &RuntimeHooks::new(), &home, &LandOptions::default(), &remote)
    .await
    .expect("the final step is recorded");
  assert_eq!(stepped.state, STATE_REBASE_CONFLICT, "{stepped:?}");
  assert!(stepped.final_step_taken, "{stepped:?}");
  assert_eq!(stepped.fix_rounds, MAX_FIX_ROUNDS, "{stepped:?}");
  let cause = stepped.error.clone().expect("the record names the cause");
  assert!(cause.contains("tracked.txt") && cause.contains("final step"), "{cause}");
  assert_eq!(main_tip(&work).await, tip, "nothing is pushed");
}

/// The chain's final step on a rebase conflict: the run that resolves the named path gets one final review of the
/// resolved head, and that review lands it.
#[tokio::test]
#[ignore = "integration"]
async fn a_rebase_conflict_with_no_fix_round_left_takes_one_final_review_and_lands() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, work, sha) = conflicting_task(root.path(), SESSION_FINAL_STEP).await;
  let ctx = TaskLanding::load(&home, SESSION_FINAL_STEP, &test_config(&home)).await.expect("the task session loads");
  let spent = LandingRecord {
    state: STATE_REVIEW_NEEDED.to_string(),
    fix_rounds: MAX_FIX_ROUNDS,
    approved_sha: Some(sha.clone()),
    ..queue_record(703, &sha)
  };
  write_landing_record(&ctx.session_dir, &spent).expect("the record is written");
  move_origin_main(root.path(), "mover", "tracked.txt", "main side\n");
  let base = main_tip(&work).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let options = LandOptions { review: review_guard(&sha), ..LandOptions::default() };

  let stepped =
    land_in(&ctx, &RuntimeHooks::new(), &home, &options, &remote).await.expect("the final step is recorded");
  assert_eq!(stepped.state, STATE_REBASE_CONFLICT, "{stepped:?}");
  assert!(stepped.final_step_taken, "{stepped:?}");
  assert_eq!(main_tip(&work).await, base, "nothing is pushed");

  let fix = resolve_conflict(&work, "tracked.txt", "resolved\n");
  git_ok(&root.path().join("repo"), &["fetch", "-q", "origin", "task"]);
  let review = land_in(&ctx, &RuntimeHooks::new(), &home, &options, &remote).await.expect("the review is recorded");
  assert_eq!(review.state, STATE_FINAL_REVIEW_NEEDED, "{review:?}");
  assert_eq!(review.fix_rounds, MAX_FIX_ROUNDS, "{review:?}");
  assert!(review.final_step_taken, "{review:?}");
  assert_eq!(review.sha, fix, "the final review reads the resolved head");
  assert_eq!(main_tip(&work).await, base, "the resolution alone moves nothing on main");

  // The final review's landing writes the waiting record for the head it reviewed, and the queued command lands it. The
  // record is written as `fix_round_record` writes a fix round's, since a gated landing's draft PR lookup needs a GitHub.
  let waiting = LandingRecord { final_step_taken: review.final_step_taken, ..fix_round_record(&review, &fix) };
  write_landing_record(&ctx.session_dir, &waiting).expect("the waiting record is written");
  remote.script(&fix, vec![synthetic_runs(&[])]);
  let landed = land_scripted(&home, &ctx, &fix, &remote).await;
  assert_eq!(landed.state, STATE_LANDED, "the final review lands the resolved head: {landed:?}");
  assert_eq!(main_tip(&work).await, fix, "the resolved head is main's tip");
}

/// The chain of landing 4203389a once its review resolves the conflict. The first attempt's review
/// started at `first`, the approved head is one commit above it, and main moved past the base the
/// conflict was on, then moved again. The resolution rebases the approved head onto the newer main
/// and changes only the conflicting path, so the head takes the chain's final review. The review's
/// start is the first attempt's sha, so the check reads the approved head's change.
#[tokio::test]
#[ignore = "integration"]
async fn a_resolution_of_an_approved_head_reviewed_from_its_first_attempt_takes_the_final_review() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  // `task_clone` already commits `task.txt`, the first attempt's start; the approved head adds `tracked.txt` on top.
  let (home, work, approved) = queued_task_changed(root.path(), SESSION_FINAL_APPROVED, |work| {
    commit(work, "tracked.txt", "task side\n");
  })
  .await;
  let first = git_async(&work, &["rev-parse", "HEAD~1"]).await.expect("the first attempt's head reads");
  let ctx =
    TaskLanding::load(&home, SESSION_FINAL_APPROVED, &test_config(&home)).await.expect("the task session loads");
  let spent = LandingRecord {
    state: STATE_REVIEW_NEEDED.to_string(),
    fix_rounds: MAX_FIX_ROUNDS,
    approved_sha: Some(approved.clone()),
    ..queue_record(706, &approved)
  };
  write_landing_record(&ctx.session_dir, &spent).expect("the record is written");
  move_origin_main(root.path(), "mover", "tracked.txt", "main side\n");
  move_origin_main(root.path(), "mover-again", "other.txt", "other\n");
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let options = LandOptions { review: review_guard(&first), ..squash_options() };

  let stepped =
    land_in(&ctx, &RuntimeHooks::new(), &home, &options, &remote).await.expect("the final step is recorded");
  assert_eq!(stepped.state, STATE_REBASE_CONFLICT, "{stepped:?}");
  assert!(stepped.final_step_taken, "{stepped:?}");
  let base = main_tip(&work).await;

  let fix = resolve_conflict(&work, "tracked.txt", "resolved\n");
  git_ok(&root.path().join("repo"), &["fetch", "-q", "origin", "task"]);
  let review = land_in(&ctx, &RuntimeHooks::new(), &home, &options, &remote).await.expect("the review is recorded");
  assert_eq!(review.state, STATE_FINAL_REVIEW_NEEDED, "{review:?}");
  assert_eq!(review.sha, fix, "the final review reads the resolved head");
  assert_eq!(review.fix_rounds, MAX_FIX_ROUNDS, "{review:?}");
  assert!(review.final_step_taken, "{review:?}");
  assert_eq!(main_tip(&work).await, base, "the resolution alone moves nothing on main");

  let waiting = LandingRecord { final_step_taken: review.final_step_taken, ..fix_round_record(&review, &fix) };
  write_landing_record(&ctx.session_dir, &waiting).expect("the waiting record is written");
  remote.script(&fix, vec![synthetic_runs(&[])]);
  let landed = land_scripted(&home, &ctx, &fix, &remote).await;
  assert_eq!(landed.state, STATE_LANDED, "the final review lands the resolved head: {landed:?}");
  assert_eq!(main_tip(&work).await, fix, "the resolved head is main's tip");
}

/// A resolution that changes a path beyond the conflicting one is not the final review's head: the review is refused, and
/// nothing is pushed.
#[tokio::test]
#[ignore = "integration"]
async fn a_resolution_that_changes_another_path_is_refused_by_the_final_review() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, work, sha) = conflicting_task(root.path(), SESSION_FINAL_STEP_EXTRA).await;
  let ctx =
    TaskLanding::load(&home, SESSION_FINAL_STEP_EXTRA, &test_config(&home)).await.expect("the task session loads");
  let stepped = LandingRecord {
    state: STATE_REBASE_CONFLICT.to_string(),
    fix_rounds: MAX_FIX_ROUNDS,
    final_step_taken: true,
    approved_sha: Some(sha.clone()),
    ..queue_record(705, &sha)
  };
  write_landing_record(&ctx.session_dir, &stepped).expect("the record is written");
  move_origin_main(root.path(), "mover", "tracked.txt", "main side\n");
  let tip = main_tip(&work).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let options = LandOptions { review: review_guard(&sha), ..LandOptions::default() };

  resolve_conflict(&work, "tracked.txt", "resolved\n");
  fs::write(work.join("extra.txt"), "extra\n").expect("the extra file is written");
  git_ok(&work, &["add", "extra.txt"]);
  git_ok(&work, &["commit", "-q", "--amend", "--no-edit"]);
  git_ok(&work, &["push", "-q", "--force", "origin", "task"]);

  let refused = land_in(&ctx, &RuntimeHooks::new(), &home, &options, &remote)
    .await
    .expect_err("the review of a head that changes another path is refused");
  assert!(refused.to_string().contains("used up"), "{refused:#}");
  assert_eq!(main_tip(&work).await, tip, "nothing is pushed");
}

/// A rebase conflict after the chain's final review ends `landing-error`: the chain has no second final step.
#[tokio::test]
#[ignore = "integration"]
async fn a_rebase_conflict_after_the_final_review_ends_blocked_and_pushes_nothing() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, work, sha) = conflicting_task(root.path(), SESSION_FINAL_STEP_REPEAT).await;
  let ctx =
    TaskLanding::load(&home, SESSION_FINAL_STEP_REPEAT, &test_config(&home)).await.expect("the task session loads");
  let final_review = LandingRecord {
    state: STATE_FINAL_REVIEW_NEEDED.to_string(),
    fix_rounds: MAX_FIX_ROUNDS,
    final_step_taken: true,
    approved_sha: Some(sha.clone()),
    ..queue_record(704, &sha)
  };
  write_landing_record(&ctx.session_dir, &final_review).expect("the record is written");
  move_origin_main(root.path(), "mover", "tracked.txt", "main side\n");
  let tip = main_tip(&work).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let options = LandOptions { review: review_guard(&sha), ..LandOptions::default() };

  let blocked =
    land_in(&ctx, &RuntimeHooks::new(), &home, &options, &remote).await.expect("the blocked landing is recorded");
  assert_eq!(blocked.state, STATE_LANDING_ERROR, "{blocked:?}");
  let cause = blocked.error.clone().expect("the record names the cause");
  assert!(cause.contains("tracked.txt") && cause.contains("used up"), "{cause}");
  assert_eq!(main_tip(&work).await, tip, "nothing is pushed");
}

/// Lands the task's change on origin's main from a clone named `name`, under a message of its own, so main holds the
/// same change under a commit of its own.
fn land_same_change_on_main(root: &Path, name: &str) {
  let work = root.join(name);
  let origin = root.join("origin.git");
  git_ok(
    root,
    &[
      "clone",
      "-q",
      origin.to_str().expect("the origin path is UTF-8"),
      work.to_str().expect("the work path is UTF-8"),
    ],
  );
  fs::write(work.join("task.txt"), "task\n").expect("the file is written");
  git_ok(&work, &["add", "."]);
  git_ok(
    &work,
    &[
      "-c",
      "user.name=Synthetic",
      "-c",
      "user.email=synthetic@example.test",
      "commit",
      "-q",
      "-m",
      "the same change, landed by another task",
    ],
  );
  git_ok(&work, &["push", "-q", "origin", "main"]);
}

/// A change that main already holds under a commit of its own: the rebase leaves the head no commit, so the landing is
/// armed without a draft PR, and the queued landing records the base commit that holds the change.
#[tokio::test]
#[ignore = "integration"]
async fn a_change_already_on_the_base_lands_as_the_base_commit_that_holds_it() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, work, _) = queued_task(root.path(), SESSION_CONFLICT_BASE).await;
  let mut ctx =
    TaskLanding::load(&home, SESSION_CONFLICT_BASE, &test_config(&home)).await.expect("the task session loads");
  let (owner, _) = stub_owner(root.path(), &work, SESSION_CONFLICT_BASE);
  ctx.queue_program = owner.program.clone();
  land_same_change_on_main(root.path(), "mover");
  let base = main_tip(&work).await;
  git_ok(&root.path().join("repo"), &["fetch", "-q", "origin", "main"]);
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);

  let waiting = land_in(&ctx, &RuntimeHooks::new(), &home, &LandOptions::default(), &remote)
    .await
    .expect("the landing is armed for the head the rebase left");
  assert_eq!(waiting.state, STATE_WAITING, "{waiting:?}");
  assert_eq!(waiting.sha, base, "the rebase left the head at the base commit");
  remote.script(&base, vec![synthetic_runs(&[])]);
  let landed = land_scripted(&home, &ctx, &base, &remote).await;
  assert_eq!(landed.state, STATE_LANDED, "the base holds the change, and its checks are green: {landed:?}");
  assert_eq!(landed.sha, base, "the record names the base commit that holds the change");
  assert_eq!(main_tip(&work).await, base, "nothing new is pushed");
}

/// The task's head and its parent for the verdict tests: the gated repository's task clone, with its context and its
/// session loaded from the `SESSION_VERDICT` session.
async fn head_task_verdict(root: &Path) -> (PathBuf, TaskLanding, String, String, PathBuf) {
  let (home, work, sha) = queued_task(root, SESSION_VERDICT).await;
  let base = main_tip(&work).await;
  let ctx = TaskLanding::load(&home, SESSION_VERDICT, &test_config(&home)).await.expect("the task session loads");
  (home, ctx, sha, base, work)
}

/// Pushes one commit that a later landing would write to origin's main, from `outside`, and returns its sha.
async fn advance_main(outside: &Path) -> String {
  assert!(git::git_stdout(outside, &["fetch", "-q", "origin", "main"], GIT_WRITE_TIMEOUT, "git fetch").await.0);
  let tree = git_async(outside, &["rev-parse", "origin/main^{tree}"]).await.expect("the main tree reads");
  let commit = git_async(
    outside,
    &[
      "-c",
      "user.name=Synthetic",
      "-c",
      "user.email=synthetic@example.test",
      "commit-tree",
      &tree,
      "-p",
      "origin/main",
      "-m",
      "a later main commit",
    ],
  )
  .await
  .expect("the later commit is made");
  let push = format!("{commit}:refs/heads/main");
  assert!(git::git_stdout(outside, &["push", "-q", "origin", &push], GIT_WRITE_TIMEOUT, "git push").await.0);
  commit
}

/// A red of the head that the newest main commit no longer holds is not counted when the record is read back: the
/// verdict names it as ignored, and the record's own red stays where the observation left it.
#[tokio::test]
#[ignore = "integration"]
async fn a_red_that_a_later_main_commit_fixes_is_not_counted_when_the_record_is_read_back() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, ctx, sha, _, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let failing = red("rust-test", "push");
  remote.fails(&sha, &failing, &["land::tests::breaks"]);
  remote.script(&sha, vec![synthetic_runs(std::slice::from_ref(&failing))]);
  let record = land_scripted(&home, &ctx, &sha, &remote).await;
  assert_eq!(record.state, STATE_CI_FAILED, "the head is the newest main when it is observed");
  let later = advance_main(&outside).await;
  remote.script(&later, vec![synthetic_runs(&[])]);
  let verdict = post_merge::record_verdict(&remote, &ctx, &record).await.expect("the record reads back");
  assert!(verdict.new.is_empty(), "the newest main does not hold the failure: {}", verdict.ignored.len());
  assert_eq!(verdict.ignored.len(), 1, "the ignored red is named");
  assert_eq!(verdict.main.as_deref(), Some(later.as_str()));
}

/// A red of the head that the newest main commit already lacks when the head is observed lands: the observation judges
/// the head against the newest main, not against the head alone.
#[tokio::test]
#[ignore = "integration"]
async fn a_red_the_newest_main_lacks_at_the_observation_lands_the_head() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_, ctx, sha, base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let failing = red("rust-test", "push");
  remote.fails(&sha, &failing, &["land::tests::breaks"]);
  remote.script(&sha, vec![synthetic_runs(std::slice::from_ref(&failing))]);
  let later = advance_main(&outside).await;
  remote.script(&later, vec![synthetic_runs(&[])]);
  let written =
    LandingRecord { pushed_at: Some(now_rfc3339()), base_before: Some(base.clone()), ..queue_record(701, &sha) };
  let record = post_merge::observe(&remote, &ctx, written, CADENCE).await.expect("the head observes");
  assert_eq!(record.state, STATE_LANDED);
}

/// A head that adds eleven failures to its parent's two lands when a later main commit repairs them. The landed record
/// lists exactly the eleven, which are the failures the head adds, and it names the later commit. The parent's two stay
/// out of the list. The synthetic fixture has no `rust-integration` check, so the failures sit under `rust-test`.
#[tokio::test]
#[ignore = "integration"]
async fn a_landed_head_lists_the_failures_a_later_main_commit_repaired() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_, ctx, sha, base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let job = red("rust-test", "push");
  remote.fails(&base, &job, &PARENT_INTEGRATION);
  remote.script(&base, vec![synthetic_runs(std::slice::from_ref(&job))]);
  let head: Vec<&str> = PARENT_INTEGRATION.iter().chain(&ADDED_INTEGRATION).copied().collect();
  remote.fails(&sha, &job, &head);
  remote.script(&sha, vec![synthetic_runs(std::slice::from_ref(&job))]);
  let later = advance_main(&outside).await;
  remote.script(&later, vec![synthetic_runs(&[])]);
  let written =
    LandingRecord { pushed_at: Some(now_rfc3339()), base_before: Some(base.clone()), ..queue_record(701, &sha) };
  let record = post_merge::observe(&remote, &ctx, written, CADENCE).await.expect("the head observes");
  assert_eq!(record.state, STATE_LANDED, "{record:?}");
  let listed: Vec<String> = record.new_failures.iter().flatten().filter_map(|failure| failure.test.clone()).collect();
  assert_eq!(listed, ADDED_INTEGRATION.map(str::to_string), "{record:?}");
  assert!(record.error.as_deref().is_some_and(|error| error.contains(&later)), "{record:?}");
}

/// A red job whose JUnit report names no failing test is repaired by a later main commit, and the landed record names the
/// job as unreadable by test, rather than passing it silently.
#[tokio::test]
#[ignore = "integration"]
async fn a_landed_head_names_a_red_job_whose_report_names_no_test() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_, ctx, sha, base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let job = red("rust-test", "push");
  remote.script(&sha, vec![synthetic_runs(std::slice::from_ref(&job))]);
  let later = advance_main(&outside).await;
  remote.script(&later, vec![synthetic_runs(&[])]);
  let written =
    LandingRecord { pushed_at: Some(now_rfc3339()), base_before: Some(base.clone()), ..queue_record(701, &sha) };
  let record = post_merge::observe(&remote, &ctx, written, CADENCE).await.expect("the head observes");
  assert_eq!(record.state, STATE_LANDED, "{record:?}");
  let listed: Vec<(String, Option<String>)> =
    record.new_failures.iter().flatten().map(|failure| (failure.check.clone(), failure.test.clone())).collect();
  assert_eq!(listed, [named("rust-test", None)], "{record:?}");
  assert!(record.error.as_deref().is_some_and(|error| error.contains("cannot be read by test")), "{record:?}");
}

/// A red of the head that the newest main commit still holds, under the same test and detail, counts when the record is
/// read back, so the delivery refuses it.
#[tokio::test]
#[ignore = "integration"]
async fn a_red_the_newest_main_still_holds_counts_when_the_record_is_read_back() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, ctx, sha, _, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let failing = red("rust-test", "push");
  remote.fails(&sha, &failing, &["land::tests::breaks"]);
  remote.script(&sha, vec![synthetic_runs(std::slice::from_ref(&failing))]);
  let record = land_scripted(&home, &ctx, &sha, &remote).await;
  assert_eq!(record.state, STATE_CI_FAILED);
  let later = advance_main(&outside).await;
  remote.fails(&later, &failing, &["land::tests::breaks"]);
  remote.script(&later, vec![synthetic_runs(std::slice::from_ref(&failing))]);
  let verdict = post_merge::record_verdict(&remote, &ctx, &record).await.expect("the record reads back");
  assert_eq!(named_failures(&verdict), [named("rust-test", Some("land::tests::breaks"))]);
  assert!(verdict.ignored.is_empty());
}

/// The new failures of a verdict, named as `(check, test)` pairs.
fn named_failures(verdict: &main_verdict::Verdict) -> Vec<(String, Option<String>)> {
  verdict.new.iter().map(|failure| (failure.check.clone(), failure.test.clone())).collect()
}

/// A newest main whose checks are still pending when the head's watch time has passed times the head out, and the
/// record names the pending run of that main commit.
#[tokio::test]
#[ignore = "integration"]
async fn a_newest_main_still_running_at_the_watch_limit_times_the_head_out_and_names_its_run() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_, ctx, sha, base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let failing = red("rust-test", "push");
  remote.fails(&sha, &failing, &["land::tests::breaks"]);
  remote.script(&sha, vec![synthetic_runs(std::slice::from_ref(&failing))]);
  let later = advance_main(&outside).await;
  remote.script(&later, vec![pending_runs()]);
  let written = LandingRecord {
    pushed_at: Some("2020-01-01T00:00:00Z".to_string()),
    base_before: Some(base.clone()),
    ..queue_record(701, &sha)
  };
  let record = post_merge::observe(&remote, &ctx, written, CADENCE).await.expect("the head observes");
  assert_eq!(record.state, STATE_CI_TIMEOUT);
  let error = record.error.expect("the record names the pending newest main");
  assert!(error.contains(&later), "{error}");
}

/// A red that the parent also fails under the same test does not wait on the newest main commit: the record reads back
/// with no counted failure while main's checks still run, and the red is named as ignored.
#[tokio::test]
#[ignore = "integration"]
async fn an_inherited_red_does_not_wait_on_a_running_newest_main() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, ctx, sha, base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let failing = red("rust-test", "push");
  remote.fails(&base, &failing, &["land::tests::breaks"]);
  remote.script(&base, vec![synthetic_runs(std::slice::from_ref(&failing))]);
  remote.fails(&sha, &failing, &["land::tests::breaks"]);
  remote.script(&sha, vec![synthetic_runs(std::slice::from_ref(&failing))]);
  let record = land_scripted(&home, &ctx, &sha, &remote).await;
  assert_eq!(record.state, STATE_LANDED, "the parent failed the same test");
  let later = advance_main(&outside).await;
  remote.script(&later, vec![pending_runs()]);
  let verdict = post_merge::record_verdict(&remote, &ctx, &record).await.expect("the record reads back");
  assert!(verdict.new.is_empty());
  assert_eq!(verdict.ignored.len(), 1, "the inherited red is named");
}

const SESSION_WAIT_TIMEOUT: &str = "00000000-0000-4000-8000-000000000050";
const SESSION_WAIT_ENTER: &str = "00000000-0000-4000-8000-000000000051";
const SESSION_WAIT_FAILS: &str = "00000000-0000-4000-8000-000000000052";
const SESSION_WAIT_REFUSED: &str = "00000000-0000-4000-8000-000000000053";
const SESSION_WAIT_RACED: &str = "00000000-0000-4000-8000-000000000054";

/// A queued task at `pr` in the profile home `root`, with the clones a queued wait uses. The queued landing runs in a
/// scratch worktree of `repo`, the task session's repository, so a stub of its queue reads goes on `repo`'s `origin`.
/// `holder_work` takes the turn, and `outside` is the merge remote of the landing.
struct Waiting {
  repo: PathBuf,
  holder_work: PathBuf,
  outside: PathBuf,
  ctx: TaskLanding,
  sha: String,
}

async fn waiting_task(root: &Path, session_id: &str, pr: u64) -> Waiting {
  let repo = synthetic_queue_repo(root, "main");
  // `TaskLanding::load` reads the repository's owner and name from its origin URL, which a file URL carries.
  let origin_url = format!("file://{}", root.join("origin.git").display());
  git_ok(&repo, &["remote", "set-url", "origin", &origin_url]);
  let work = task_clone(root, "task");
  // The repository a worktree is cut from holds the task's commits, so the queued landing reads the head from it.
  git_ok(&repo, &["fetch", "-q", "origin", "task"]);
  let holder_work = task_clone(root, "holder");
  let outside = task_clone(root, "outside");
  write_task_session(root, session_id, &repo, &work, "task");
  let mut ctx = TaskLanding::load(root, session_id, &test_config(root)).await.expect("the task session loads");
  let sha = head(&work);
  write_landing_record(&ctx.session_dir, &queue_record(pr, &sha)).expect("the landing record is written");
  let (owner, _program_log) = stub_owner(root, &work, session_id);
  ctx.queue_program = owner.program.clone();
  Waiting { repo, holder_work, outside, ctx, sha }
}

/// Takes the turn in `holder_work`, so a queued landing waits behind it until the returned claim releases it.
async fn hold_turn(holder_work: &Path) -> land_queue::Claim {
  let holder_site = land_queue::Site::new(holder_work.to_path_buf());
  let main_tip = git_async(holder_work, &["rev-parse", "origin/main"]).await.expect("the main tip reads");
  let mut holder = land_queue::Claim::direct(&holder_site, 600, &main_tip);
  assert_eq!(holder.take_turn().await.expect("the holder takes the turn"), land_queue::Take::Taken);
  holder
}

/// A queued wait whose queue read reaches its limit once keeps its entry, polls the queue again, and lands once the
/// holder releases the turn.
#[tokio::test]
#[ignore = "integration"]
async fn a_queued_wait_keeps_its_entry_through_one_timed_out_queue_read_and_lands() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let mut task = waiting_task(root.path(), SESSION_WAIT_TIMEOUT, 901).await;
  task.ctx.queue_wait =
    land_queue::merge::QueueWait { bound: Duration::from_secs(30), read_limit: Duration::from_millis(300) };
  let owner_key = land_queue::owner_token(SESSION_WAIT_TIMEOUT).expect("the session id names a token");
  let observer = land_queue::Site::new(task.holder_work.clone());
  let mut holder = hold_turn(&task.holder_work).await;
  let remote = QueueRemote::new(&task.outside);
  let registry = RuntimeHooks::new();
  let mut run = Box::pin(queued_landing(&task.ctx, &registry, root.path(), &task.sha, &remote, CADENCE));
  let entry = wait_for_entry(&observer, &owner_key, 901, &mut run).await;
  // The landing's next queue read hangs past its limit once; the reads after it run the real upload-pack.
  first_read_through_stub(root.path(), &task.repo, HANG);
  let marked = root.path().join("upload-pack-stub.marked");
  let (released, end) = tokio::join!(
    async {
      tokio::time::timeout(Duration::from_secs(10), async {
        while !marked.exists() {
          tokio::time::sleep(Duration::from_millis(5)).await;
        }
      })
      .await
      .expect("the landing's queue read ran");
      // Past the read limit, the wait has polled again, with its entry still queued.
      tokio::time::sleep(Duration::from_millis(700)).await;
      let view = observer.read().await.expect("the queue reads");
      assert!(
        view.entry_of(901, &owner_key).is_some_and(|(name, _)| name.refname() == entry.refname),
        "the entry stayed queued through the timed-out read"
      );
      holder.release().await
    },
    run
  );
  released.expect("the holder releases the turn");
  assert_eq!(landed_record(end, "the queued landing").state, STATE_LANDED_NO_CI);
}

/// The body of a stub call that hangs past the read limit. `cat` waits on the client's stdin, which the client holds
/// open until the read limit kills it; then `cat` reads end-of-file and exits, so no process outlives the test.
const HANG: &str = "exec cat >/dev/null";

/// Routes the clone's reads through a script in place of `git upload-pack`: the `call`-th call hangs past the read
/// limit, and each other call runs the real upload-pack. The calls are counted from the first one after the script.
fn hang_read_on_call(root: &Path, work: &Path, call: usize) {
  let counter = root.join("upload-pack-calls.count");
  let body = format!(
    "n=$(cat '{counter}' 2>/dev/null || echo 0); n=$((n + 1)); echo $n > '{counter}'\n\
     if [ $n -eq {call} ]; then {HANG}; fi\n\
     exec git upload-pack \"$@\"",
    counter = counter.display()
  );
  reads_through_stub(root, work, &body);
}

/// A queued landing whose enter read, its second queue read, reaches its limit once still lands. The first read is
/// the gate's default-branch read, which runs before the queue is entered.
#[tokio::test]
#[ignore = "integration"]
async fn a_queued_landing_whose_enter_read_times_out_once_lands() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let mut task = waiting_task(root.path(), SESSION_WAIT_ENTER, 902).await;
  task.ctx.queue_wait =
    land_queue::merge::QueueWait { bound: Duration::from_secs(30), read_limit: Duration::from_millis(300) };
  hang_read_on_call(root.path(), &task.repo, 2);
  let remote = QueueRemote::new(&task.outside);
  let registry = RuntimeHooks::new();
  let end = queued_landing(&task.ctx, &registry, root.path(), &task.sha, &remote, CADENCE).await;
  assert_eq!(landed_record(end, "the queued landing").state, STATE_LANDED_NO_CI);
}

/// A queue remote that keeps failing ends a queued wait at its bound, names the failed read, and removes the entry.
#[tokio::test]
#[ignore = "integration"]
async fn a_queued_wait_whose_queue_reads_keep_failing_ends_at_its_bound_and_names_the_read() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let mut task = waiting_task(root.path(), SESSION_WAIT_FAILS, 903).await;
  let bound = Duration::from_secs(3);
  task.ctx.queue_wait = land_queue::merge::QueueWait { bound, read_limit: Duration::from_millis(300) };
  let owner_key = land_queue::owner_token(SESSION_WAIT_FAILS).expect("the session id names a token");
  let observer = land_queue::Site::new(task.holder_work.clone());
  let mut holder = hold_turn(&task.holder_work).await;
  let remote = QueueRemote::new(&task.outside);
  let registry = RuntimeHooks::new();
  // The bound counts from the start of the queued landing, so the clock starts before the landing does.
  let queued_at = Instant::now();
  let mut run = Box::pin(queued_landing(&task.ctx, &registry, root.path(), &task.sha, &remote, CADENCE));
  wait_for_entry(&observer, &owner_key, 903, &mut run).await;
  // Every queue read fails from now on. Pushes do not run upload-pack, so the landing's refs can still be removed.
  reads_through_stub(root.path(), &task.repo, "echo 'fatal: the remote end hung up unexpectedly' >&2; exit 128");
  let error = match run.await {
    Err(error) => error,
    Ok(_) => panic!("the wait ends in an error at its bound"),
  };
  let waited = queued_at.elapsed();
  let text = format!("{error:#}");
  // The wait polls, its reads fail, and it ends only at its bound.
  assert!(waited >= bound, "the wait polled until its bound: {waited:?}; {text}");
  assert!(text.contains("git ls-remote failed"), "the error names the failed read: {text}");
  assert!(text.contains("hung up unexpectedly"), "the error carries the remote's text: {text}");
  let recorded = read_landing_record(&task.ctx.session_dir).expect("the record reads").expect("the record is written");
  assert_eq!(recorded.state, STATE_LANDING_ERROR);
  assert!(recorded.error.unwrap_or_default().contains("git ls-remote failed"), "the record names the failed read");
  let view = observer.read().await.expect("the queue reads");
  assert!(view.entry_of(903, &owner_key).is_none(), "the ended landing removed its entry");
  holder.release().await.expect("the holder releases the turn");
}

/// A queue remote that refuses a waiting landing ends it at the refused read: the refusal is not retried in the wait.
#[tokio::test]
#[ignore = "integration"]
async fn a_queued_wait_refused_by_the_queue_remote_ends_at_the_refused_read() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let mut task = waiting_task(root.path(), SESSION_WAIT_REFUSED, 904).await;
  task.ctx.queue_wait =
    land_queue::merge::QueueWait { bound: Duration::from_secs(30), read_limit: Duration::from_millis(300) };
  let owner_key = land_queue::owner_token(SESSION_WAIT_REFUSED).expect("the session id names a token");
  let observer = land_queue::Site::new(task.holder_work.clone());
  let mut holder = hold_turn(&task.holder_work).await;
  let remote = QueueRemote::new(&task.outside);
  let registry = RuntimeHooks::new();
  let mut run = Box::pin(queued_landing(&task.ctx, &registry, root.path(), &task.sha, &remote, CADENCE));
  wait_for_entry(&observer, &owner_key, 904, &mut run).await;
  // Every queue read is refused from now on. Each read is logged, so the log counts the reads the wait made.
  let reads_log = root.path().join("upload-pack-reads.log");
  reads_through_stub(
    root.path(),
    &task.repo,
    &format!("echo read >> '{}'; echo 'Permission denied (publickey).' >&2; exit 255", reads_log.display()),
  );
  let started = Instant::now();
  let error = match run.await {
    Err(error) => error,
    Ok(_) => panic!("the queue remote refuses the waiting landing"),
  };
  assert!(started.elapsed() < Duration::from_secs(10), "the refusal ended the landing at once");
  assert!(format!("{error:#}").contains("Permission denied"), "the error carries the refusal: {error:#}");
  let reads = fs::read_to_string(&reads_log).expect("the stub logged its reads");
  assert_eq!(reads.lines().count(), 1, "the landing ended on the first refused read: {reads}");
  assert!(observer.read().await.expect("the queue reads").entry_of(904, &owner_key).is_none(), "the entry is removed");
  holder.release().await.expect("the holder releases the turn");
}

/// Enters `count` entries of other pull requests from the outside clone, behind the waiting landing. Returns their refs.
async fn enter_decoys(task: &Waiting, count: u64) -> Vec<String> {
  let site = land_queue::Site::new(task.outside.clone());
  let main_tip = git_async(&task.outside, &["rev-parse", "origin/main"]).await.expect("the main tip reads");
  let mut refnames = Vec::new();
  for k in 0..count {
    let name = land_queue::EntryName::new(1_797_000_000_000 + k, 9100 + k, "0123456789abcdef");
    land_queue::Claim::enter(&site, &name, &main_tip).await.expect("the other entry enters");
    refnames.push(name.refname());
  }
  refnames
}

/// Routes the clone's reads through a script in place of `git upload-pack`. Each call runs upload-pack, then removes the
/// `n`-th of `removed` from origin, where `n` counts the calls. The script's stdout closes only when it exits, so the
/// client's next read starts after that removal. A read that lists a ref the call before removed fails at its fetch.
fn remove_after_each_read(root: &Path, work: &Path, origin: &Path, removed: &[String]) {
  let counter = root.join("upload-pack-race.count");
  let mut body = format!(
    "n=$(cat '{c}' 2>/dev/null || echo 0); n=$((n + 1)); echo $n > '{c}'\n\
     git upload-pack \"$@\"; rc=$?\n",
    c = counter.display()
  );
  for (k, refname) in removed.iter().enumerate() {
    body.push_str(&format!(
      "if [ $n -eq {} ]; then git --git-dir='{}' update-ref -d '{refname}'; fi\n",
      k + 1,
      origin.display()
    ));
  }
  body.push_str("exit $rc");
  reads_through_stub(root, work, &body);
}

/// The number of calls that the stub of `remove_after_each_read` has counted.
fn read_count(counter: &Path) -> usize {
  std::fs::read_to_string(counter).ok().and_then(|text| text.trim().parse().ok()).unwrap_or(0)
}

/// A queued wait whose three attempts of one queue read each lose a listed entry to another client's removal keeps its
/// entry, reads again at its next poll, and lands once the holder releases the turn.
#[tokio::test]
#[ignore = "integration"]
async fn a_queued_wait_whose_read_attempts_all_lose_a_listed_entry_keeps_its_entry_and_lands() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let mut task = waiting_task(root.path(), SESSION_WAIT_RACED, 904).await;
  task.ctx.queue_wait =
    land_queue::merge::QueueWait { bound: Duration::from_secs(30), read_limit: Duration::from_millis(300) };
  let owner_key = land_queue::owner_token(SESSION_WAIT_RACED).expect("the session id names a token");
  let observer = land_queue::Site::new(task.holder_work.clone());
  let mut holder = hold_turn(&task.holder_work).await;
  let remote = QueueRemote::new(&task.outside);
  let registry = RuntimeHooks::new();
  let mut run = Box::pin(queued_landing(&task.ctx, &registry, root.path(), &task.sha, &remote, CADENCE));
  wait_for_entry(&observer, &owner_key, 904, &mut run).await;
  // Three attempts of one read make six calls, and each attempt lists one entry that its fetch then finds removed.
  let removed = enter_decoys(&task, 6).await;
  let counter = root.path().join("upload-pack-race.count");
  remove_after_each_read(root.path(), &task.repo, &root.path().join("origin.git"), &removed);
  let (released, end) = tokio::join!(
    async {
      tokio::time::timeout(Duration::from_secs(10), async {
        // Calls 7 and 8 are the wait's next read, which finds the queue without the removed entries.
        while read_count(&counter) < 8 {
          tokio::time::sleep(Duration::from_millis(5)).await;
        }
      })
      .await
      .expect("the wait read again after its three failed attempts");
      holder.release().await
    },
    run
  );
  released.expect("the holder releases the turn");
  assert_eq!(landed_record(end, "the queued landing").state, STATE_LANDED_NO_CI);
}

/// How many seconds past now the rate limit of these tests holds: longer than the bound leaves a watch that started near
/// its limit, so an observation that counts the limited time as CI time times out inside the window.
const RATE_LIMIT_HOLD_SECS: i64 = 5;

/// The current epoch second, the form GitHub's rate-limit reset takes.
fn epoch_now() -> i64 {
  time::OffsetDateTime::now_utc().unix_timestamp()
}

/// The RFC 3339 time `secs` seconds before now, as a push time is recorded.
fn seconds_ago(secs: i64) -> String {
  (time::OffsetDateTime::now_utc() - time::Duration::seconds(secs))
    .format(&time::format_description::well_known::Rfc3339)
    .expect("the RFC 3339 format accepts the time")
}

/// A newest main that the primary rate limit holds past the watch's bound lands the head once the limit resets: the time
/// spent rate-limited does not count against the CI watch.
#[tokio::test]
#[ignore = "integration"]
async fn a_newest_main_the_rate_limit_holds_past_the_bound_still_lands_the_head() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_, ctx, sha, base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let failing = red("rust-test", "push");
  remote.fails(&sha, &failing, &["land::tests::breaks"]);
  remote.script(&sha, vec![synthetic_runs(std::slice::from_ref(&failing))]);
  let later = advance_main(&outside).await;
  remote.script(&later, vec![synthetic_runs(&[])]);
  remote.rate_limit_until(&later, epoch_now() + RATE_LIMIT_HOLD_SECS);
  let written = LandingRecord {
    pushed_at: Some(seconds_ago(TIMEOUT_SECS - 1)),
    base_before: Some(base),
    ..queue_record(701, &sha)
  };
  let record = post_merge::observe(&remote, &ctx, written, CADENCE).await.expect("the head observes");
  assert_eq!(record.state, STATE_LANDED, "{:?}", record.error);
}

/// A head whose check runs the primary rate limit holds past the watch's bound lands once the limit resets.
#[tokio::test]
#[ignore = "integration"]
async fn a_head_the_rate_limit_holds_past_the_bound_lands_once_the_limit_resets() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_, ctx, sha, base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  remote.rate_limit_until(&sha, epoch_now() + RATE_LIMIT_HOLD_SECS);
  let written = LandingRecord {
    pushed_at: Some(seconds_ago(TIMEOUT_SECS - 1)),
    base_before: Some(base),
    ..queue_record(701, &sha)
  };
  let record = post_merge::observe(&remote, &ctx, written, CADENCE).await.expect("the head observes");
  assert_eq!(record.state, STATE_LANDED, "{:?}", record.error);
}

/// A red head whose JUnit report the rate limit refuses waits for the reset and reads the report then: the parent failed
/// the same test, so the head lands. A refused report is no landing error.
#[tokio::test]
#[ignore = "integration"]
async fn a_report_the_rate_limit_refuses_is_read_after_the_reset_and_the_head_lands() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_, ctx, sha, base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let failing = red("rust-test", "push");
  remote.fails(&base, &failing, &["land::tests::breaks"]);
  remote.script(&base, vec![synthetic_runs(std::slice::from_ref(&failing))]);
  remote.fails(&sha, &failing, &["land::tests::breaks"]);
  remote.script(&sha, vec![synthetic_runs(std::slice::from_ref(&failing))]);
  remote.report_rate_limit_until(&sha, &failing, epoch_now() + RATE_LIMIT_HOLD_SECS);
  let written = LandingRecord { pushed_at: Some(seconds_ago(60)), base_before: Some(base), ..queue_record(701, &sha) };
  let record = post_merge::observe(&remote, &ctx, written, CADENCE).await.expect("the head observes");
  assert_eq!(record.state, STATE_LANDED, "{:?}", record.error);
}

/// A newest main that the primary rate limit holds beyond the watch's allowance ends the head's watch as ci-timeout. The
/// record names the rate limit and the merged head, and does not claim the newest main is still running.
#[tokio::test]
#[ignore = "integration"]
async fn a_newest_main_the_rate_limit_holds_beyond_the_allowance_names_the_limit_and_the_merge() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_, ctx, sha, base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let failing = red("rust-test", "push");
  remote.fails(&sha, &failing, &["land::tests::breaks"]);
  remote.script(&sha, vec![synthetic_runs(std::slice::from_ref(&failing))]);
  let later = advance_main(&outside).await;
  remote.script(&later, vec![synthetic_runs(&[])]);
  remote.rate_limit_until(&later, epoch_now() + 7200);
  let written = LandingRecord {
    pushed_at: Some(seconds_ago(TIMEOUT_SECS - 1)),
    base_before: Some(base),
    ..queue_record(701, &sha)
  };
  let record = post_merge::observe(&remote, &ctx, written, CADENCE).await.expect("the head observes");
  assert_eq!(record.state, STATE_CI_TIMEOUT);
  let error = record.error.expect("the record names the rate limit");
  assert!(error.contains("rate limit"), "{error}");
  assert!(error.contains("merged"), "{error}");
  assert!(error.contains(&sha), "{error}");
  assert!(!error.contains("still running"), "{error}");
}

/// A check run of `name` on `event` that waits for a runner: queued since `since`, with no conclusion yet.
fn queued_run(name: &str, event: &str, since: &str) -> ObservedRun {
  ObservedRun { queued: true, started_at: Some(since.to_string()), ..synthetic_run(name, event, None) }
}

/// A check run of `name` on `event` that started at `started_at`, after its queue wait, and concluded green.
fn started_green(name: &str, event: &str, started_at: &str) -> ObservedRun {
  ObservedRun { started_at: Some(started_at.to_string()), ..synthetic_run(name, event, Some("success")) }
}

/// The queue wait of the tests below that end in a landing: two hours, well under `QUEUE_WAIT`.
const TWO_HOURS_SECS: i64 = 2 * 60 * 60;

/// A head whose required check waits two hours for a runner and then passes lands: the queued time is not CI time.
#[tokio::test]
#[ignore = "integration"]
async fn a_head_queued_for_two_hours_then_passing_lands() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_, ctx, sha, base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let queued_since = seconds_ago(TWO_HOURS_SECS);
  remote.job_created("rust-test", &queued_since);
  remote.script(
    &sha,
    vec![
      synthetic_runs(&[queued_run("rust-test", "pull_request", &queued_since)]),
      synthetic_runs(&[started_green("rust-test", "pull_request", &seconds_ago(1))]),
    ],
  );
  let written = LandingRecord {
    pushed_at: Some(seconds_ago(TWO_HOURS_SECS + 100)),
    base_before: Some(base),
    ..queue_record(701, &sha)
  };
  let record = post_merge::observe(&remote, &ctx, written, CADENCE).await.expect("the head observes");
  assert_eq!(record.state, STATE_LANDED, "{:?}", record.error);
}

/// A newest main whose required check waits two hours for a runner and then passes still lands a red head: the time that
/// the main's tip waits is not CI time either.
#[tokio::test]
#[ignore = "integration"]
async fn a_newest_main_queued_for_two_hours_then_passing_still_lands_the_head() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_, ctx, sha, base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let failing = red("rust-test", "push");
  remote.fails(&sha, &failing, &["land::tests::breaks"]);
  remote.script(&sha, vec![synthetic_runs(std::slice::from_ref(&failing))]);
  let later = advance_main(&outside).await;
  let queued_since = seconds_ago(TWO_HOURS_SECS);
  remote.job_created("rust-test", &queued_since);
  remote.script(
    &later,
    vec![
      synthetic_runs(&[queued_run("rust-test", "push", &queued_since)]),
      synthetic_runs(&[started_green("rust-test", "push", &seconds_ago(1))]),
    ],
  );
  let written = LandingRecord {
    pushed_at: Some(seconds_ago(TWO_HOURS_SECS + 100)),
    base_before: Some(base),
    ..queue_record(701, &sha)
  };
  let record = post_merge::observe(&remote, &ctx, written, CADENCE).await.expect("the head observes");
  assert_eq!(record.state, STATE_LANDED, "{:?}", record.error);
}

/// A base commit whose required check waits two hours for a runner and then passes does not end the head's watch.
#[tokio::test]
#[ignore = "integration"]
async fn a_base_queued_for_two_hours_then_passing_lands() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_, ctx, sha, base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let queued_since = seconds_ago(TWO_HOURS_SECS);
  remote.job_created("rust-test", &queued_since);
  remote.script(
    &base,
    vec![
      synthetic_runs(&[queued_run("rust-test", "push", &queued_since)]),
      synthetic_runs(&[started_green("rust-test", "push", &seconds_ago(1))]),
    ],
  );
  let written = LandingRecord {
    pushed_at: Some(seconds_ago(TWO_HOURS_SECS + 100)),
    base_before: Some(base),
    ..queue_record(701, &sha)
  };
  let record = post_merge::observe(&remote, &ctx, written, CADENCE).await.expect("the head observes");
  assert_eq!(record.state, STATE_LANDED, "{:?}", record.error);
}

/// A head whose required check waits two hours and then fails ends ci-failed: the queue hides no failure. The newest main
/// fails the same test, so the failure is not cleared by a later commit.
#[tokio::test]
#[ignore = "integration"]
async fn a_head_queued_for_two_hours_then_red_ends_ci_failed() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_, ctx, sha, base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let queued_since = seconds_ago(TWO_HOURS_SECS);
  remote.job_created("rust-test", &queued_since);
  let failing = ObservedRun { started_at: Some(seconds_ago(1)), ..red("rust-test", "pull_request") };
  remote.fails(&sha, &failing, &["land::tests::breaks"]);
  remote.script(
    &sha,
    vec![
      synthetic_runs(&[queued_run("rust-test", "pull_request", &queued_since)]),
      synthetic_runs(std::slice::from_ref(&failing)),
    ],
  );
  let later = advance_main(&outside).await;
  let tip_red = red("rust-test", "push");
  remote.fails(&later, &tip_red, &["land::tests::breaks"]);
  remote.script(&later, vec![synthetic_runs(std::slice::from_ref(&tip_red))]);
  let written = LandingRecord {
    pushed_at: Some(seconds_ago(TWO_HOURS_SECS + 100)),
    base_before: Some(base),
    ..queue_record(701, &sha)
  };
  let record = post_merge::observe(&remote, &ctx, written, CADENCE).await.expect("the head observes");
  assert_eq!(record.state, STATE_CI_FAILED, "{:?}", record.error);
}

/// A check that runs past the watch's bound without concluding ends the watch as ci-timeout: the queue time before its
/// start is left out, and its running time is not.
#[tokio::test]
#[ignore = "integration"]
async fn a_check_running_past_the_timeout_ends_ci_timeout() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_, ctx, sha, base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  remote.job_created("rust-test", &seconds_ago(TIMEOUT_SECS + 101));
  let running = ObservedRun {
    started_at: Some(seconds_ago(TIMEOUT_SECS + 100)),
    ..synthetic_run("rust-test", "pull_request", None)
  };
  remote.script(&sha, vec![synthetic_runs(&[running])]);
  let written = LandingRecord {
    pushed_at: Some(seconds_ago(TIMEOUT_SECS + 300)),
    base_before: Some(base),
    ..queue_record(701, &sha)
  };
  let record = post_merge::observe(&remote, &ctx, written, CADENCE).await.expect("the head observes");
  assert_eq!(record.state, STATE_CI_TIMEOUT, "{:?}", record.error);
  let error = record.error.as_deref().unwrap_or_default();
  assert!(error.contains("rust-test (pull_request)"), "the record names the check still running: {error}");
}

/// A reference commit of main whose checks run past the watch's bound ends the watch as ci-timeout, and the record names
/// the check of that commit that did not conclude.
#[tokio::test]
#[ignore = "integration"]
async fn a_reference_commit_still_running_past_the_timeout_ends_ci_timeout_naming_its_check() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_, ctx, sha, base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  remote.script(&base, vec![pending_runs()]);
  let written = LandingRecord {
    pushed_at: Some(seconds_ago(TIMEOUT_SECS + 300)),
    base_before: Some(base.clone()),
    ..queue_record(701, &sha)
  };
  let record = post_merge::observe(&remote, &ctx, written, CADENCE).await.expect("the head observes");
  assert_eq!(record.state, STATE_CI_TIMEOUT, "{:?}", record.error);
  let error = record.error.as_deref().unwrap_or_default();
  assert!(error.contains(&format!("the reference commit {base}")), "the record names the reference: {error}");
  assert!(error.contains("rust-test (push)"), "the record names the check still running: {error}");
}

/// A check that waits past `QUEUE_WAIT` for a runner ends the watch as ci-timeout, and the record names the check that never
/// got a runner.
#[tokio::test]
#[ignore = "integration"]
async fn a_check_queued_past_the_bound_ends_ci_timeout_naming_the_missing_runner() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_, ctx, sha, base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let bound = QUEUE_WAIT.as_secs() as i64;
  remote.script(&sha, vec![synthetic_runs(&[queued_run("rust-test", "pull_request", &seconds_ago(bound + 100))])]);
  let written =
    LandingRecord { pushed_at: Some(seconds_ago(bound + 200)), base_before: Some(base), ..queue_record(701, &sha) };
  let record = post_merge::observe(&remote, &ctx, written, CADENCE).await.expect("the head observes");
  assert_eq!(record.state, STATE_CI_TIMEOUT, "{:?}", record.error);
  let error = record.error.expect("the record names the check that never got a runner");
  assert!(error.contains("rust-test"), "{error}");
  assert!(error.contains("never got a runner"), "{error}");
}

/// A head whose required check got its runner only after the queue bound had passed, and then failed, ends ci-failed:
/// the bound ends a watch only while a check still waits, so the queue hides no failure.
#[tokio::test]
#[ignore = "integration"]
async fn a_red_check_that_got_its_runner_past_the_queue_bound_ends_ci_failed() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_, ctx, sha, base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let bound = QUEUE_WAIT.as_secs() as i64;
  remote.job_created("rust-test", &seconds_ago(bound + 100));
  let failing = ObservedRun { started_at: Some(seconds_ago(1)), ..red("rust-test", "pull_request") };
  remote.fails(&sha, &failing, &["land::tests::breaks"]);
  remote.script(&sha, vec![synthetic_runs(std::slice::from_ref(&failing))]);
  let later = advance_main(&outside).await;
  let tip_red = red("rust-test", "push");
  remote.fails(&later, &tip_red, &["land::tests::breaks"]);
  remote.script(&later, vec![synthetic_runs(std::slice::from_ref(&tip_red))]);
  let written =
    LandingRecord { pushed_at: Some(seconds_ago(bound + 200)), base_before: Some(base), ..queue_record(701, &sha) };
  let record = post_merge::observe(&remote, &ctx, written, CADENCE).await.expect("the head observes");
  assert_eq!(record.state, STATE_CI_FAILED, "{:?}", record.error);
}

/// A head that main holds, landed red when `red`, with its record left as an unobserved write: no command observes its
/// CI. The stub owner serves the session's wakes, and the head's CI reads are refused by the rate limit until `reset`.
struct OnMain {
  home: PathBuf,
  ctx: TaskLanding,
  remote: QueueRemote,
  sha: String,
  base: String,
  log: PathBuf,
  /// The epoch second at which the rate limit lifts.
  reset: i64,
}

/// The fixture whose head's CI reads are refused for `hold_secs` seconds. The limit starts once the fixture is built, so
/// a slow build cannot let the limit lift before the read.
async fn on_main_unread(root: &Path, red_head: bool, hold_secs: i64) -> OnMain {
  let (home, mut ctx, sha, base, work) = head_task_verdict(root).await;
  let outside = task_clone(root, "outside");
  let remote = QueueRemote::new(&outside);
  if red_head {
    let failing = red("rust-test", "push");
    remote.fails(&sha, &failing, &["land::tests::breaks"]);
    remote.script(&sha, vec![synthetic_runs(std::slice::from_ref(&failing))]);
  }
  land_scripted(&home, &ctx, &sha, &remote).await;
  write_landing_record(&ctx.session_dir, &unobserved_write(&sha, &base)).expect("the record is written");
  let (owner, log) = stub_owner(&home, &work, SESSION_VERDICT);
  ctx.queue_program = owner.program.clone();
  let reset = epoch_now() + hold_secs;
  remote.rate_limit_until(&sha, reset);
  OnMain { home, ctx, remote, sha, base, log, reset }
}

/// The calls that the stub owner logged as wake registrations.
fn registrations(log: &Path) -> Vec<String> {
  if !log.exists() {
    return Vec::new();
  }
  fs::read_to_string(log)
    .expect("the stub logs the calls")
    .lines()
    .filter(|line| line.contains("session trigger"))
    .map(str::to_string)
    .collect()
}

/// Asserts that exactly one re-read of `sha` is registered, and that it sleeps until at or after `reset`, an epoch second.
fn assert_one_reread_at_reset(log: &Path, sha: &str, reset: i64) {
  let calls = registrations(log);
  assert_eq!(calls.len(), 1, "one re-read is registered: {calls:?}");
  let call = &calls[0];
  assert!(call.contains(&format!("land queue run --sha {sha}")), "{call}");
  assert!(call.contains(&format!("--max-wait {}", land_queue::WAKE_MAX_WAIT_SECS)), "{call}");
  let sleep = call.split("sleep ").nth(1).and_then(|rest| rest.split(';').next()).expect("the command sleeps");
  let wait: i64 = sleep.trim().parse().expect("the sleep is whole seconds");
  assert!(epoch_now() + wait >= reset, "the re-read starts before the reset {reset}: {call}");
}

/// Removes the pending wakes of the session at `session_dir`, as a wake does once its command has run.
fn clear_wakes(session_dir: &Path) {
  for entry in fs::read_dir(layout::triggers_dir(session_dir)).expect("the triggers directory reads") {
    fs::remove_file(entry.expect("the trigger entry reads").path()).expect("the trigger file is removed");
  }
}

/// A judge that the rate limit refuses, on a commit that main holds, leaves the record `waiting` with one re-read
/// registered at the reset, and no landing error. A repeat read registers nothing more. After the reset, the green CI
/// lands the commit.
#[tokio::test]
#[ignore = "integration"]
async fn a_judge_the_rate_limit_refuses_waits_for_one_reread_and_lands_when_green() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let on_main = on_main_unread(root.path(), false, 2).await;
  let reset = on_main.reset;
  let held = standing::settle(&on_main.remote, &on_main.ctx, unobserved_write(&on_main.sha, &on_main.base), None)
    .await
    .expect("the refused read is held, not failed");
  assert_eq!(held.record.state, STATE_WAITING, "{:?}", held.record.error);
  assert!(held.on_main, "main holds the commit");
  let error = held.record.error.clone().expect("the record names the unread CI");
  assert!(error.contains(&on_main.sha) && error.contains("rate limit") && error.contains("unread"), "{error}");
  assert_one_reread_at_reset(&on_main.log, &on_main.sha, reset);

  let repeat =
    standing::settle(&on_main.remote, &on_main.ctx, held.record.clone(), None).await.expect("the repeat read reads");
  assert_eq!(repeat.record.state, STATE_WAITING, "{:?}", repeat.record.error);
  assert_eq!(registrations(&on_main.log).len(), 1, "the repeat registers no second re-read");

  tokio::time::sleep(Duration::from_secs(3)).await;
  on_main.remote.rate_limit_until(&on_main.sha, epoch_now() + 5);
  clear_wakes(&on_main.ctx.session_dir);
  let landed = landed_record(
    queued_landing(&on_main.ctx, &RuntimeHooks::new(), &on_main.home, &on_main.sha, &on_main.remote, CADENCE).await,
    "the re-read wake",
  );
  assert_eq!(landed.state, STATE_LANDED, "{:?}", landed.error);
  assert_eq!(registrations(&on_main.log).len(), 1, "the running re-read waits out its next limit");
}

/// The same judge, with a red required check after the reset: the landing ends `ci-failed` and names its new failure.
#[tokio::test]
#[ignore = "integration"]
async fn a_judge_the_rate_limit_refuses_ends_ci_failed_when_the_reread_finds_red() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let on_main = on_main_unread(root.path(), true, 2).await;
  let reset = on_main.reset;
  let held = standing::settle(&on_main.remote, &on_main.ctx, unobserved_write(&on_main.sha, &on_main.base), None)
    .await
    .expect("the refused read is held, not failed");
  assert_eq!(held.record.state, STATE_WAITING, "{:?}", held.record.error);
  assert_one_reread_at_reset(&on_main.log, &on_main.sha, reset);

  tokio::time::sleep(Duration::from_secs(3)).await;
  clear_wakes(&on_main.ctx.session_dir);
  let failed = landed_record(
    queued_landing(&on_main.ctx, &RuntimeHooks::new(), &on_main.home, &on_main.sha, &on_main.remote, CADENCE).await,
    "the re-read wake",
  );
  assert_eq!(failed.state, STATE_CI_FAILED, "{:?}", failed.error);
}

/// A delivery read that GitHub rate-limits refuses delivery, stores the unread CI as `waiting`, and registers one re-read.
#[tokio::test]
#[ignore = "integration"]
async fn a_rate_limited_delivery_read_holds_the_report_for_one_reread() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let on_main = on_main_unread(root.path(), false, 5).await;
  let mut record = unobserved_write(&on_main.sha, &on_main.base);
  record.state = STATE_LANDED.to_string();
  record.checks = vec![ci_gate::CheckRow {
    name: "rust-test".to_string(),
    conclusion: Some("failure".to_string()),
    url: None,
    completed_at: None,
  }];
  let delivery = delivery::check(
    &on_main.remote,
    Some(&on_main.ctx),
    &on_main.ctx.repo_path,
    &on_main.ctx.base_branch,
    Some(&record),
    &on_main.sha,
  )
  .await
  .expect("the rate-limited delivery read is recorded");
  let delivery::Delivery::Refused { reason } = delivery else { panic!("the refused read delivered the work") };
  assert!(reason.contains("rate limit") && reason.contains("unread"), "{reason}");
  let stored = read_landing_record(&on_main.ctx.session_dir)
    .expect("the landing record reads")
    .expect("the landing record exists");
  assert_eq!(stored.state, STATE_WAITING, "the read is neither a passed nor a failed CI");
  assert!(stored.error.as_deref().is_some_and(|error| error.contains(&on_main.sha)), "{:?}", stored.error);
  assert_one_reread_at_reset(&on_main.log, &on_main.sha, on_main.reset);
}

/// A judge read that fails for a reason other than the rate limit ends as `landing-error`, as it does without a limit.
#[tokio::test]
#[ignore = "integration"]
async fn a_judge_read_error_that_is_no_rate_limit_stays_a_landing_error() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let on_main = on_main_unread(root.path(), false, 0).await;
  on_main.remote.fail_observation_after("GitHub refused the check runs", &on_main.base);
  let settled = standing::settle(&on_main.remote, &on_main.ctx, unobserved_write(&on_main.sha, &on_main.base), None)
    .await
    .expect("the error is recorded, not raised");
  assert_eq!(settled.record.state, STATE_LANDING_ERROR, "{:?}", settled.record.error);
  let error = settled.record.error.expect("the record names the cause");
  assert!(error.contains("GitHub refused the check runs"), "{error}");
  assert!(registrations(&on_main.log).is_empty(), "no re-read is registered for another error");
}
