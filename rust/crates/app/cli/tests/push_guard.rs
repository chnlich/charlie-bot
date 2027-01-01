//! The `charliebot push-guard` process tests. Each pushes from a real worktree through the wrapper hook into a bare
//! origin, with a synthetic task's run token in the environment, and reads back the origin's refs.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Instant;

use charliebot_core::run_token::{self, RUN_TOKEN_ENV, RunTokenClaims};
use charliebot_services::backend::Env;
use charliebot_store::metadata::{SessionMetadata, TaskProfile, TaskSpec, TaskType};
use charliebot_tasks::land_queue::TURN_REF;
use charliebot_tasks::outbound_hooks_env;
use charliebot_tasks::push_guard_env::{
  HOOKS_DIR, LAND_QUEUE_PUSH_ENV, LAND_QUEUE_PUSH_SET, write_hooks,
};
use serde_json::json;
use tempfile::TempDir;

const TASK_SESSION: &str = "0f4c2a8e-1b2c-4d3e-8f40-516273849501";
const TASK_RUN: &str = "1a8b7c6d-1b2c-4d3e-8f40-516273849501";
const TASK_BRANCH: &str = "charliebot/task-1794400001-1a8b7c6d";
const ACCESS_KEY: &str = "test-key";
const ZERO_SHA: &str = "0000000000000000000000000000000000000000";
/// One waiting landing queue entry, in the form `EntryName` spells: a 13-digit order time, a PR, and an owner.
const QUEUE_ENTRY: &str = "refs/land-queue/1794355200000-1-owner";

/// Git isolated from the host's global and system configuration, so a host's hooks or signing never reach the test.
fn git(dir: &Path, args: &[&str]) -> String {
  let output = Command::new("git")
    .arg("-C")
    .arg(dir)
    .env("GIT_CONFIG_GLOBAL", "/dev/null")
    .env("GIT_CONFIG_NOSYSTEM", "1")
    .args(args)
    .output()
    .expect("git runs");
  assert!(
    output.status.success(),
    "git {args:?} failed: {}",
    String::from_utf8_lossy(&output.stderr)
  );
  String::from_utf8(output.stdout).expect("git prints UTF-8").trim().to_string()
}

fn write_executable(path: &Path, text: &str) {
  fs::create_dir_all(path.parent().expect("a hook has a parent directory"))
    .expect("the hook directory is created");
  charliebot_shell_harness::write_executable(path, text);
}

fn stderr(output: &Output) -> String {
  String::from_utf8_lossy(&output.stderr).into_owned()
}

/// One synthetic task: a bare origin, a main checkout, a worktree on the task branch with one commit, and the
/// profile home that holds the task's session, run record, credentials and wrapper hook.
struct Venue {
  root: TempDir,
  origin: PathBuf,
  repo: PathBuf,
  worktree: PathBuf,
  home: PathBuf,
  token: String,
}

impl Venue {
  fn new() -> Venue {
    let root = tempfile::tempdir().expect("a temporary directory");
    let origin = root.path().join("origin.git");
    fs::create_dir_all(&origin).expect("the origin directory is created");
    git(&origin, &["init", "-q", "--bare", "--initial-branch=main"]);

    let repo = root.path().join("repo");
    fs::create_dir(&repo).expect("the repository directory is created");
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.name", "Synthetic"]);
    git(&repo, &["config", "user.email", "synthetic@example.test"]);
    fs::write(repo.join("base.txt"), "base\n").expect("the base file is written");
    git(&repo, &["add", "base.txt"]);
    git(&repo, &["commit", "-q", "-m", "base"]);
    git(&repo, &["remote", "add", "origin", origin.to_str().expect("the origin path is UTF-8")]);
    git(&repo, &["push", "-q", "origin", "main"]);

    let worktree = root.path().join("worktree");
    git(
      &repo,
      &[
        "worktree",
        "add",
        "-q",
        "-b",
        TASK_BRANCH,
        worktree.to_str().expect("the path is UTF-8"),
        "main",
      ],
    );
    fs::write(worktree.join("task.txt"), "task\n").expect("the task file is written");
    git(&worktree, &["add", "task.txt"]);
    git(&worktree, &["commit", "-q", "-m", "task"]);

    let home = root.path().join("home");
    let run_dir = home.join("sessions").join(TASK_SESSION).join("data").join("runs").join(TASK_RUN);
    fs::create_dir_all(&run_dir).expect("the run directory is created");
    fs::write(home.join("credentials.yaml"), format!("charliebot:\n  access_key: {ACCESS_KEY}\n"))
      .expect("the credentials are written");
    let token = run_token::sign_run_token(
      &RunTokenClaims {
        session_id: TASK_SESSION.to_string(),
        run_id: TASK_RUN.to_string(),
        agent: "worker".to_string(),
      },
      ACCESS_KEY,
    )
    .expect("the token signs");

    let venue = Venue { root, origin, repo, worktree, home, token };
    venue.set_task_type(TaskType::Implement);
    venue.set_run_kind("work");
    write_hooks(&venue.hooks_dir(), Path::new(env!("CARGO_BIN_EXE_charliebot")))
      .expect("the wrappers are written");
    venue
  }

  fn hooks_dir(&self) -> PathBuf {
    self.home.join(HOOKS_DIR)
  }

  fn session_dir(&self) -> PathBuf {
    self.home.join("sessions").join(TASK_SESSION)
  }

  fn run_dir(&self) -> PathBuf {
    self.session_dir().join("data").join("runs").join(TASK_RUN)
  }

  fn set_task_type(&self, task_type: TaskType) {
    self.write_task(Some(task_type), None);
  }

  /// Clears the task type of the record, as a record that names no type reads.
  fn clear_task_type(&self) {
    self.write_task(None, None);
  }

  /// Gives the task the force-push grant on `branch`, and records `start_tip` as the tip that the work run's start
  /// recorded for the granted branch. The server writes both: the grant at dispatch, the tip at the run's launch.
  fn grant(&self, branch: &str, start_tip: &str) {
    self.write_task(Some(TaskType::Implement), Some(branch));
    self.write_run("work", Some(start_tip));
  }

  fn write_task(&self, task_type: Option<TaskType>, force_push_branch: Option<&str>) {
    let mut metadata = SessionMetadata::new(TASK_SESSION, "push guard task", TaskProfile::Worker);
    metadata.task = Some(TaskSpec {
      goal: "push guard task".to_string(),
      repo_path: Some(self.repo.display().to_string()),
      base_branch: Some("main".to_string()),
      task_type,
      force_push_branch: force_push_branch.map(str::to_string),
      ..TaskSpec::default()
    });
    fs::write(self.session_dir().join("metadata.json"), metadata.to_json_string(&[], false))
      .expect("the session metadata is written");
  }

  fn set_run_kind(&self, kind: &str) {
    self.write_run(kind, None);
  }

  fn write_run(&self, kind: &str, start_tip: Option<&str>) {
    let mut run = json!({
      "id": TASK_RUN,
      "session_id": TASK_SESSION,
      "kind": kind,
      "repo_path": self.repo.display().to_string(),
      "base_branch": "main",
      "branch_name": TASK_BRANCH,
      "worktree_path": self.worktree.display().to_string(),
    });
    if let Some(tip) = start_tip {
      run["force_push_start_sha"] = json!(tip);
    }
    fs::write(self.run_dir().join("metadata.json"), run.to_string())
      .expect("the run record is written");
  }

  /// Creates `name` on origin at the worktree's `HEAD` with plain git, outside the guard, as the remote holds it when a
  /// granted run starts. Returns the tip origin now holds.
  fn seed_origin_branch(&self, name: &str) -> String {
    git(&self.worktree, &["push", "-q", "origin", &format!("HEAD:refs/heads/{name}")]);
    self.origin_ref(name).expect("the seeded branch is on origin")
  }

  /// Rewrites the worktree's history: the worktree is reset to `main` and commits a file of its own, so the commit is
  /// not a descendant of the worktree's earlier `HEAD`. Returns the new `HEAD`.
  fn rewrite_history(&self) -> String {
    git(&self.worktree, &["reset", "-q", "--hard", "main"]);
    self.stage("rewritten.txt", "rewritten\n");
    git(&self.worktree, &["commit", "-q", "-m", "rewritten"]);
    self.worktree_sha()
  }

  /// A second rewrite, on top of `rewrite_history`: a new file of its own, again not a descendant of `HEAD`.
  fn rewrite_history_again(&self) -> String {
    git(&self.worktree, &["commit", "-q", "--amend", "-m", "rewritten again"]);
    self.worktree_sha()
  }

  fn worktree_sha(&self) -> String {
    git(&self.worktree, &["rev-parse", "HEAD"])
  }

  /// A `git push` command that carries the run identity and the wrapper's `core.hooksPath` entry.
  fn push_command(&self, remote: &str, refspec: &[&str]) -> Command {
    let mut command = Command::new("git");
    command
      .arg("-C")
      .arg(&self.worktree)
      .arg("push")
      .arg(remote)
      .args(refspec)
      .env("CHARLIEBOT_HOME", &self.home)
      .env(RUN_TOKEN_ENV, &self.token)
      .env("GIT_CONFIG_GLOBAL", "/dev/null")
      .env("GIT_CONFIG_NOSYSTEM", "1")
      .env("GIT_CONFIG_COUNT", "1")
      .env("GIT_CONFIG_KEY_0", "core.hooksPath")
      .env("GIT_CONFIG_VALUE_0", self.hooks_dir());
    command
  }

  fn push(&self, remote: &str, refspec: &[&str]) -> Output {
    self.push_command(remote, refspec).output().expect("git push runs")
  }

  /// A `git push` to origin that carries the landing queue's marker, as `Site::push` makes the queue's own writes.
  fn queue_push(&self, refspec: &[&str]) -> Output {
    self
      .push_command("origin", refspec)
      .env(LAND_QUEUE_PUSH_ENV, LAND_QUEUE_PUSH_SET)
      .output()
      .expect("git push runs")
  }

  /// The turn and the queue refs on origin, one line per ref; empty when the queue holds none.
  fn origin_queue_refs(&self) -> String {
    git(
      &self.origin,
      &["for-each-ref", "--format=%(objectname) %(refname)", "refs/land-turn", "refs/land-queue"],
    )
  }

  /// A `git commit` command in the worktree that carries the run identity and the wrapper's `core.hooksPath` entry.
  fn commit_command(&self, message: &str) -> Command {
    self.guarded_git(&self.worktree, &["commit", "-q", "-m", message])
  }

  /// A `git` command in `dir` that carries the run identity and the wrapper's `core.hooksPath` entry.
  fn guarded_git(&self, dir: &Path, args: &[&str]) -> Command {
    let mut command = Command::new("git");
    command
      .arg("-C")
      .arg(dir)
      .args(args)
      .env("CHARLIEBOT_HOME", &self.home)
      .env(RUN_TOKEN_ENV, &self.token)
      .env("GIT_CONFIG_GLOBAL", "/dev/null")
      .env("GIT_CONFIG_NOSYSTEM", "1")
      .env("GIT_CONFIG_COUNT", "1")
      .env("GIT_CONFIG_KEY_0", "core.hooksPath")
      .env("GIT_CONFIG_VALUE_0", self.hooks_dir());
    command
  }

  /// A commit hook run directly as Git runs it from the worktree, with the run identity in its environment.
  fn wrapper_command(&self, hook: &str) -> Command {
    let mut command = Command::new(self.hooks_dir().join(hook));
    command
      .current_dir(&self.worktree)
      .env("CHARLIEBOT_HOME", &self.home)
      .env(RUN_TOKEN_ENV, &self.token)
      .env("GIT_CONFIG_GLOBAL", "/dev/null")
      .env("GIT_CONFIG_NOSYSTEM", "1")
      .env("GIT_CONFIG_COUNT", "1")
      .env("GIT_CONFIG_KEY_0", "core.hooksPath")
      .env("GIT_CONFIG_VALUE_0", self.hooks_dir());
    command
  }

  fn commit(&self, message: &str) -> Output {
    self.commit_command(message).output().expect("git commit runs")
  }

  /// Write `contents` to `name` in the worktree and stage it for the next commit.
  fn stage(&self, name: &str, contents: &str) {
    fs::write(self.worktree.join(name), contents).expect("the commit file is written");
    git(&self.worktree, &["add", name]);
  }

  /// The subject of the worktree's `HEAD` commit.
  fn head_subject(&self) -> String {
    git(&self.worktree, &["log", "-1", "--format=%s"])
  }

  /// The origin's commit for `name`, or `None` when the bare repository has no such ref.
  fn origin_ref(&self, name: &str) -> Option<String> {
    let output = Command::new("git")
      .args(["--git-dir"])
      .arg(&self.origin)
      .args(["rev-parse", "--verify", "--quiet"])
      .arg(format!("refs/heads/{name}"))
      .output()
      .expect("git runs");
    output.status.success().then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
  }
}

#[test]
#[ignore = "integration"]
fn an_implement_run_pushes_its_own_branch_and_refuses_every_other_ref() {
  let venue = Venue::new();
  let own = format!("refs/heads/{TASK_BRANCH}");
  let sha = venue.worktree_sha();

  let output = venue.push("origin", &[&own]);
  assert!(output.status.success(), "{}", stderr(&output));
  assert_eq!(venue.origin_ref(TASK_BRANCH), Some(sha));

  fs::write(venue.worktree.join("next.txt"), "next\n").expect("the next file is written");
  git(&venue.worktree, &["add", "next.txt"]);
  git(&venue.worktree, &["commit", "-q", "-m", "next"]);
  let next = venue.worktree_sha();
  let output = venue.push("origin", &[&own]);
  assert!(output.status.success(), "{}", stderr(&output));
  assert_eq!(venue.origin_ref(TASK_BRANCH), Some(next.clone()));

  let main_before = venue.origin_ref("main");
  for remote_ref in ["refs/heads/main", "refs/heads/improve/example-1", "refs/notes/review"] {
    let output = venue.push("origin", &[&format!("HEAD:{remote_ref}")]);
    assert!(!output.status.success(), "{remote_ref} was pushed");
    let message = stderr(&output);
    assert!(message.contains("refuses to push"), "{message}");
    assert!(message.contains(remote_ref), "{message}");
    assert!(message.contains("charliebot land"), "{message}");
  }

  git(&venue.worktree, &["tag", "v1"]);
  let output = venue.push("origin", &["refs/tags/v1"]);
  assert!(!output.status.success(), "the tag was pushed");
  assert!(stderr(&output).contains("refs/tags/v1"));

  assert_eq!(venue.origin_ref("main"), main_before);
  assert_eq!(venue.origin_ref(TASK_BRANCH), Some(next));
}

#[test]
#[ignore = "integration"]
fn a_force_push_and_a_branch_delete_are_refused() {
  let venue = Venue::new();
  let own = format!("refs/heads/{TASK_BRANCH}");
  assert!(venue.push("origin", &[&own]).status.success());
  let tip = venue.origin_ref(TASK_BRANCH).expect("the task branch is on origin");

  git(&venue.worktree, &["reset", "-q", "--hard", "main"]);
  let output = venue.push("origin", &["--force", &format!("HEAD:{own}")]);
  assert!(!output.status.success(), "the force push was allowed");
  assert!(stderr(&output).contains("not a fast-forward"), "{}", stderr(&output));
  assert_eq!(venue.origin_ref(TASK_BRANCH), Some(tip.clone()));

  let output = venue.push("origin", &[&format!(":{TASK_BRANCH}")]);
  assert!(!output.status.success(), "the branch delete was allowed");
  assert!(stderr(&output).contains("deleting"), "{}", stderr(&output));
  assert_eq!(venue.origin_ref(TASK_BRANCH), Some(tip));
}

#[test]
#[ignore = "integration"]
fn a_push_to_another_remote_is_refused() {
  let venue = Venue::new();
  let other = venue.root.path().join("other.git");
  fs::create_dir_all(&other).expect("the other origin is created");
  git(&other, &["init", "-q", "--bare"]);
  git(&venue.worktree, &["remote", "add", "upstream", other.to_str().expect("the path is UTF-8")]);

  let own = format!("refs/heads/{TASK_BRANCH}");
  let output = venue.push("upstream", &[&own]);
  assert!(!output.status.success(), "the push to upstream was allowed");
  assert!(stderr(&output).contains("upstream"), "{}", stderr(&output));
  assert_eq!(venue.origin_ref(TASK_BRANCH), None);
}

/// The branch that a force-push grant names in these tests, and its full ref.
const GRANTED: &str = "sync/example-main";
const GRANTED_REF: &str = "refs/heads/sync/example-main";

#[test]
#[ignore = "integration"]
fn a_granted_run_force_pushes_its_branch_under_a_lease_on_an_unmoved_tip() {
  let venue = Venue::new();
  let start = venue.seed_origin_branch(GRANTED);
  venue.grant(GRANTED, &start);

  let rewritten = venue.rewrite_history();
  let lease = format!("--force-with-lease={GRANTED_REF}:{start}");
  let output = venue.push("origin", &[&lease, &format!("HEAD:{GRANTED_REF}")]);
  assert!(output.status.success(), "{}", stderr(&output));
  assert_eq!(venue.origin_ref(GRANTED), Some(rewritten));
}

#[test]
#[ignore = "integration"]
fn a_granted_run_refuses_a_tip_that_moved_after_its_start_under_a_lease_or_a_plain_force() {
  let venue = Venue::new();
  let start = venue.seed_origin_branch(GRANTED);
  venue.grant(GRANTED, &start);

  // Another writer moves the granted branch after this run started, and the worker fetches the move.
  venue.stage("moved.txt", "moved\n");
  git(&venue.worktree, &["commit", "-q", "-m", "moved"]);
  let moved = venue.worktree_sha();
  git(&venue.worktree, &["push", "-q", "origin", &format!("HEAD:{GRANTED_REF}")]);
  git(&venue.worktree, &["fetch", "-q", "origin"]);
  assert_eq!(venue.origin_ref(GRANTED), Some(moved.clone()));
  venue.rewrite_history();

  let refusal = format!("{GRANTED_REF} moved after this run started");
  let lease = format!("--force-with-lease={GRANTED_REF}:{moved}");
  let output = venue.push("origin", &[&lease, &format!("HEAD:{GRANTED_REF}")]);
  assert!(!output.status.success(), "a lease push over a moved tip was allowed");
  assert!(stderr(&output).contains(&refusal), "{}", stderr(&output));
  assert_eq!(venue.origin_ref(GRANTED), Some(moved.clone()));

  let output = venue.push("origin", &["--force", &format!("HEAD:{GRANTED_REF}")]);
  assert!(!output.status.success(), "a plain force push over a moved tip was allowed");
  assert!(stderr(&output).contains(&refusal), "{}", stderr(&output));
  assert_eq!(venue.origin_ref(GRANTED), Some(moved));
}

#[test]
#[ignore = "integration"]
fn a_granted_run_refuses_every_other_push_and_names_the_granted_branch() {
  let venue = Venue::new();
  let start = venue.seed_origin_branch(GRANTED);
  venue.grant(GRANTED, &start);
  let other = venue.root.path().join("other.git");
  fs::create_dir_all(&other).expect("the other origin is created");
  git(&other, &["init", "-q", "--bare"]);
  git(&venue.worktree, &["remote", "add", "upstream", other.to_str().expect("the path is UTF-8")]);
  let main_before = venue.origin_ref("main");

  let delete = format!(":{GRANTED}");
  let granted_upstream = format!("HEAD:{GRANTED_REF}");
  let refusals: [(&str, &str); 4] = [
    ("origin", "HEAD:refs/heads/main"),
    ("origin", "HEAD:refs/heads/improve/example-1"),
    ("origin", delete.as_str()),
    ("upstream", granted_upstream.as_str()),
  ];
  for (remote, refspec) in refusals {
    let output = venue.push(remote, &[refspec]);
    assert!(!output.status.success(), "{refspec} to {remote} was allowed");
    assert!(stderr(&output).contains(GRANTED_REF), "{refspec} to {remote}: {}", stderr(&output));
  }
  assert_eq!(venue.origin_ref("main"), main_before);
  assert_eq!(venue.origin_ref(GRANTED), Some(start));
}

#[test]
#[ignore = "integration"]
fn a_stored_grant_on_the_default_branch_of_an_unlisted_repository_is_refused_at_the_push() {
  let venue = Venue::new();
  let start = venue.origin_ref("main").expect("origin holds main");
  venue.grant("main", &start);
  fs::write(venue.home.join("config.yaml"), "github:\n  direct_land_repos: []\n")
    .expect("the config is written");
  venue.rewrite_history();

  let lease = format!("--force-with-lease=refs/heads/main:{start}");
  let output = venue.push("origin", &[&lease, "HEAD:refs/heads/main"]);
  assert!(!output.status.success(), "the default branch was force-pushed");
  assert!(stderr(&output).contains("github.direct_land_repos"), "{}", stderr(&output));
  assert_eq!(venue.origin_ref("main"), Some(start));

  let start = venue.seed_origin_branch(GRANTED);
  venue.grant(GRANTED, &start);
  let rewritten = venue.rewrite_history_again();
  let lease = format!("--force-with-lease={GRANTED_REF}:{start}");
  let output = venue.push("origin", &[&lease, &format!("HEAD:{GRANTED_REF}")]);
  assert!(output.status.success(), "{}", stderr(&output));
  assert_eq!(venue.origin_ref(GRANTED), Some(rewritten));
}

#[test]
#[ignore = "integration"]
fn a_run_without_the_grant_refuses_a_force_push_of_the_same_branch() {
  let venue = Venue::new();
  let start = venue.seed_origin_branch(GRANTED);
  venue.rewrite_history();

  let lease = format!("--force-with-lease={GRANTED_REF}:{start}");
  let output = venue.push("origin", &[&lease, &format!("HEAD:{GRANTED_REF}")]);
  assert!(!output.status.success(), "the force push was allowed");
  assert!(
    stderr(&output).contains("only the run's own task branch may be pushed"),
    "{}",
    stderr(&output)
  );
  assert!(!stderr(&output).contains("force-push grant"), "{}", stderr(&output));
  let output = venue.push("origin", &["--force", &format!("HEAD:{GRANTED_REF}")]);
  assert!(!output.status.success(), "the plain force push was allowed");
  assert_eq!(venue.origin_ref(GRANTED), Some(start));
}

#[test]
#[ignore = "integration"]
fn a_quick_edit_run_pushes_its_own_branch() {
  let venue = Venue::new();
  venue.set_task_type(TaskType::QuickEdit);
  let own = format!("refs/heads/{TASK_BRANCH}");
  let output = venue.push("origin", &[&own]);
  assert!(output.status.success(), "{}", stderr(&output));
  assert_eq!(venue.origin_ref(TASK_BRANCH), Some(venue.worktree_sha()));
}

#[test]
#[ignore = "integration"]
fn a_script_run_refuses_every_push() {
  let venue = Venue::new();
  venue.set_task_type(TaskType::ScriptRun);
  let own = format!("refs/heads/{TASK_BRANCH}");
  let output = venue.push("origin", &[&own]);
  assert!(!output.status.success(), "the script-run push was allowed");
  assert!(stderr(&output).contains("script-run"), "{}", stderr(&output));
  assert_eq!(venue.origin_ref(TASK_BRANCH), None);
}

#[test]
#[ignore = "integration"]
fn a_quick_edit_run_writes_the_landing_queue_refs_under_the_marker() {
  let venue = Venue::new();
  venue.set_task_type(TaskType::QuickEdit);
  let sha = venue.worktree_sha();

  let output = venue.queue_push(&[&format!("HEAD:{TURN_REF}"), &format!("HEAD:{QUEUE_ENTRY}")]);
  assert!(output.status.success(), "{}", stderr(&output));
  let refs = venue.origin_queue_refs();
  assert!(refs.contains(&format!("{sha} {TURN_REF}")), "{refs}");
  assert!(refs.contains(&format!("{sha} {QUEUE_ENTRY}")), "{refs}");

  fs::write(venue.worktree.join("next.txt"), "next\n").expect("the next file is written");
  git(&venue.worktree, &["add", "next.txt"]);
  git(&venue.worktree, &["commit", "-q", "-m", "next"]);
  let next = venue.worktree_sha();
  let output = venue.queue_push(&[&format!("HEAD:{QUEUE_ENTRY}")]);
  assert!(output.status.success(), "{}", stderr(&output));
  assert!(venue.origin_queue_refs().contains(&format!("{next} {QUEUE_ENTRY}")));

  let output = venue.queue_push(&[&format!(":{QUEUE_ENTRY}"), &format!(":{TURN_REF}")]);
  assert!(output.status.success(), "{}", stderr(&output));
  assert_eq!(venue.origin_queue_refs(), "");
}

#[test]
#[ignore = "integration"]
fn a_landing_queue_push_without_the_marker_is_refused() {
  let venue = Venue::new();
  venue.set_task_type(TaskType::QuickEdit);

  for remote_ref in [TURN_REF, QUEUE_ENTRY] {
    let output = venue.push("origin", &[&format!("HEAD:{remote_ref}")]);
    assert!(!output.status.success(), "{remote_ref} was pushed by hand");
    let message = stderr(&output);
    assert!(message.contains("refuses to push"), "{message}");
    assert!(message.contains(remote_ref), "{message}");
  }
  assert_eq!(venue.origin_queue_refs(), "");
}

#[test]
#[ignore = "integration"]
fn a_landing_queue_push_names_only_queue_refs_and_a_quick_edit_run() {
  let venue = Venue::new();
  venue.set_task_type(TaskType::QuickEdit);
  git(&venue.worktree, &["tag", "v1"]);
  let turn = format!("HEAD:{TURN_REF}");
  let own = format!("HEAD:refs/heads/{TASK_BRANCH}");
  let main_before = venue.origin_ref("main");

  let refused: [Vec<&str>; 5] = [
    vec!["HEAD:refs/heads/main"],
    vec![turn.as_str(), "HEAD:refs/heads/main"],
    vec!["refs/tags/v1"],
    vec![own.as_str()],
    vec!["HEAD:refs/land-queue/not-an-entry"],
  ];
  for refspec in &refused {
    let output = venue.queue_push(refspec);
    assert!(!output.status.success(), "{refspec:?} was pushed with the marker");
    assert!(stderr(&output).contains("refuses to push"), "{}", stderr(&output));
  }
  assert_eq!(venue.origin_queue_refs(), "", "a refused push left a queue ref");
  assert_eq!(venue.origin_ref("main"), main_before);
  assert_eq!(venue.origin_ref(TASK_BRANCH), None);
}

#[test]
#[ignore = "integration"]
fn a_landing_queue_push_is_refused_for_every_run_but_a_quick_edit_run() {
  let venue = Venue::new();
  let refspec = format!("HEAD:{TURN_REF}");
  venue.set_task_type(TaskType::Implement);
  let output = venue.queue_push(&[&refspec]);
  assert!(!output.status.success(), "an implement run wrote the queue");
  assert!(stderr(&output).contains("only a quick-edit task's"), "{}", stderr(&output));

  venue.set_task_type(TaskType::ScriptRun);
  let output = venue.queue_push(&[&refspec]);
  assert!(!output.status.success(), "a script-run wrote the queue");

  venue.clear_task_type();
  let output = venue.queue_push(&[&refspec]);
  assert!(!output.status.success(), "a run without a task type wrote the queue");
  assert_eq!(venue.origin_queue_refs(), "");
}

#[test]
#[ignore = "integration"]
fn a_missing_or_invalid_run_token_refuses_the_push() {
  let venue = Venue::new();
  let own = format!("refs/heads/{TASK_BRANCH}");

  let mut command = venue.push_command("origin", &[&own]);
  command.env_remove(RUN_TOKEN_ENV);
  let output = command.output().expect("git push runs");
  assert!(!output.status.success(), "the push without a token was allowed");
  assert!(stderr(&output).contains(RUN_TOKEN_ENV), "{}", stderr(&output));

  let mut command = venue.push_command("origin", &[&own]);
  command.env(RUN_TOKEN_ENV, "not-a-token");
  let output = command.output().expect("git push runs");
  assert!(!output.status.success(), "the push with an invalid token was allowed");
  assert!(stderr(&output).contains("does not verify"), "{}", stderr(&output));
  assert_eq!(venue.origin_ref(TASK_BRANCH), None);
}

#[test]
#[ignore = "integration"]
fn the_original_pre_push_hook_receives_the_full_stdin() {
  let venue = Venue::new();
  let log = venue.root.path().join("hook-stdin.log");
  write_executable(
    &venue.repo.join(".git/hooks/pre-push"),
    &format!("#!/bin/sh\ncat > {}\n", log.display()),
  );

  let own = format!("refs/heads/{TASK_BRANCH}");
  let sha = venue.worktree_sha();
  let output = venue.push("origin", &[&own]);
  assert!(output.status.success(), "{}", stderr(&output));
  assert_eq!(
    fs::read_to_string(&log).expect("the hook wrote its stdin"),
    format!("{own} {sha} {own} {ZERO_SHA}\n")
  );
}

#[test]
#[ignore = "integration"]
fn the_original_hook_exit_code_and_hit_file_pass_through() {
  let venue = Venue::new();
  let hooks = venue.root.path().join("repo-hooks");
  write_executable(
    &hooks.join("pre-push"),
    "#!/bin/sh\nprintf 'hit: kind=test\\n' > \"$CHARLIEBOT_CREDENTIAL_HIT_FILE\"\nexit 3\n",
  );
  git(&venue.repo, &["config", "core.hooksPath", hooks.to_str().expect("the path is UTF-8")]);

  let hit = venue.root.path().join("credential-hit");
  let own = format!("refs/heads/{TASK_BRANCH}");
  let sha = venue.worktree_sha();
  let mut command = Command::new(venue.hooks_dir().join("pre-push"));
  command
    .args(["origin", venue.origin.to_str().expect("the path is UTF-8")])
    .current_dir(&venue.worktree)
    .env("CHARLIEBOT_HOME", &venue.home)
    .env(RUN_TOKEN_ENV, &venue.token)
    .env("CHARLIEBOT_CREDENTIAL_HIT_FILE", &hit)
    .env("GIT_CONFIG_GLOBAL", "/dev/null")
    .env("GIT_CONFIG_NOSYSTEM", "1")
    .env("GIT_CONFIG_COUNT", "1")
    .env("GIT_CONFIG_KEY_0", "core.hooksPath")
    .env("GIT_CONFIG_VALUE_0", venue.hooks_dir())
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
  let mut child = command.spawn().expect("the wrapper runs");
  child
    .stdin
    .take()
    .expect("the wrapper's stdin is piped")
    .write_all(format!("{own} {sha} {own} {ZERO_SHA}\n").as_bytes())
    .expect("the ref line is written");
  let output = child.wait_with_output().expect("the wrapper exits");
  assert_eq!(output.status.code(), Some(3), "{}", stderr(&output));
  assert_eq!(fs::read_to_string(&hit).expect("the hit file is written"), "hit: kind=test\n");

  let push = venue.push("origin", &[&own]);
  assert!(!push.status.success(), "the push with a refusing hook was allowed");
  assert_eq!(venue.origin_ref(TASK_BRANCH), None);
}

#[test]
#[ignore = "integration"]
fn the_forwarded_hook_keeps_the_other_git_config_entries() {
  let venue = Venue::new();
  let hooks = venue.root.path().join("repo-hooks");
  let log = venue.root.path().join("config.log");
  write_executable(
    &hooks.join("pre-push"),
    &format!(
      "#!/bin/sh\n{{ echo \"hooks=$(git config --get core.hooksPath)\"; echo \"name=$(git config --get user.name)\"; }} > {}\n",
      log.display()
    ),
  );
  git(&venue.repo, &["config", "core.hooksPath", hooks.to_str().expect("the path is UTF-8")]);

  let own = format!("refs/heads/{TASK_BRANCH}");
  let mut command = venue.push_command("origin", &[&own]);
  command
    .env("GIT_CONFIG_COUNT", "2")
    .env("GIT_CONFIG_KEY_0", "user.name")
    .env("GIT_CONFIG_VALUE_0", "Synthetic Pusher")
    .env("GIT_CONFIG_KEY_1", "core.hooksPath")
    .env("GIT_CONFIG_VALUE_1", venue.hooks_dir());
  let output = command.output().expect("git push runs");
  assert!(output.status.success(), "{}", stderr(&output));

  let recorded = fs::read_to_string(&log).expect("the hook wrote its configuration");
  assert!(recorded.contains(&format!("hooks={}", hooks.display())), "{recorded}");
  assert!(recorded.contains("name=Synthetic Pusher"), "{recorded}");
}

#[test]
#[ignore = "integration"]
fn a_review_run_is_not_injected_and_forwards_to_the_original_hook() {
  let venue = Venue::new();
  venue.set_run_kind("review");
  let log = venue.root.path().join("review-hook.log");
  write_executable(
    &venue.repo.join(".git/hooks/pre-push"),
    &format!(
      "#!/bin/sh\n{{ echo \"path=$(git rev-parse --git-path hooks/pre-push)\"; echo 'stdin:'; cat; }} > {}\n",
      log.display()
    ),
  );

  let notes = "refs/notes/review";
  let output = venue.push("origin", &[&format!("HEAD:{notes}")]);
  assert!(output.status.success(), "{}", stderr(&output));
  let recorded = fs::read_to_string(&log).expect("the hook wrote its input");
  let original = venue.repo.join(".git/hooks/pre-push");
  assert!(recorded.contains(&format!("path={}", original.display())), "{recorded}");
  assert!(recorded.contains(notes), "{recorded}");
}

#[test]
#[ignore = "integration"]
fn a_repository_hook_path_that_names_the_wrapper_does_not_loop() {
  let venue = Venue::new();
  git(
    &venue.repo,
    &["config", "core.hooksPath", venue.hooks_dir().to_str().expect("the path is UTF-8")],
  );

  let own = format!("refs/heads/{TASK_BRANCH}");
  let output = venue.push("origin", &[&own]);
  assert!(output.status.success(), "{}", stderr(&output));
  assert_eq!(venue.origin_ref(TASK_BRANCH), Some(venue.worktree_sha()));
}

#[test]
#[ignore = "integration"]
fn a_push_leaves_the_repository_config_and_hooks_unchanged() {
  let venue = Venue::new();
  let config = venue.repo.join(".git/config");
  let before = fs::read_to_string(&config).expect("the repository config is read");

  let own = format!("refs/heads/{TASK_BRANCH}");
  assert!(venue.push("origin", &[&own]).status.success());
  assert_eq!(fs::read_to_string(&config).expect("the repository config is read"), before);
  assert!(!venue.repo.join(".git/hooks/pre-push").exists());
}

#[test]
#[ignore = "integration"]
fn a_refusing_pre_commit_hook_blocks_the_commit_and_sees_the_repository_hooks() {
  let venue = Venue::new();
  let hooks = venue.worktree.join("repo-hooks");
  let log = venue.root.path().join("pre-commit.log");
  write_executable(
    &hooks.join("pre-commit"),
    &format!(
      "#!/bin/sh\n{{ echo \"hooks=$(git rev-parse --git-path hooks)\"; echo 'pre-commit refuses' >&2; exit 3; }} > {}\n",
      log.display()
    ),
  );
  git(&venue.repo, &["config", "core.hooksPath", "repo-hooks"]);

  venue.stage("commit.txt", "commit\n");
  let output = venue.commit("a refused commit");
  assert!(!output.status.success(), "the commit was allowed");
  assert!(stderr(&output).contains("pre-commit refuses"), "{}", stderr(&output));
  let recorded = fs::read_to_string(&log).expect("the hook wrote its record");
  assert!(recorded.contains("repo-hooks"), "{recorded}");
  assert!(!recorded.contains("push-guard-hooks"), "{recorded}");
  assert_eq!(venue.head_subject(), "task");
}

#[test]
#[ignore = "integration"]
fn a_commit_msg_hook_receives_the_message_file_and_its_refusal_blocks_the_commit() {
  let venue = Venue::new();
  let hooks = venue.worktree.join("repo-hooks");
  let log = venue.root.path().join("commit-msg.log");
  write_executable(
    &hooks.join("commit-msg"),
    &format!(
      "#!/bin/sh\n{{ echo \"arg=$1\"; echo \"body=$(head -1 \"$1\")\"; }} > {}\nexit 5\n",
      log.display()
    ),
  );
  git(&venue.repo, &["config", "core.hooksPath", "repo-hooks"]);

  venue.stage("commit.txt", "commit\n");
  let output = venue.commit("the refused message");
  assert!(!output.status.success(), "the commit was allowed");
  let recorded = fs::read_to_string(&log).expect("the hook wrote its record");
  let arg = recorded
    .lines()
    .find_map(|line| line.strip_prefix("arg="))
    .expect("the hook recorded its argument");
  assert!(arg.ends_with("COMMIT_EDITMSG"), "{recorded}");
  assert!(recorded.contains("body=the refused message"), "{recorded}");
  assert_eq!(venue.head_subject(), "task");

  let message_file = venue.root.path().join("message.txt");
  fs::write(&message_file, "the refused message\n").expect("the message file is written");
  let output = Command::new(venue.hooks_dir().join("commit-msg"))
    .arg(&message_file)
    .current_dir(&venue.worktree)
    .env("CHARLIEBOT_HOME", &venue.home)
    .env(RUN_TOKEN_ENV, &venue.token)
    .env("GIT_CONFIG_GLOBAL", "/dev/null")
    .env("GIT_CONFIG_NOSYSTEM", "1")
    .env("GIT_CONFIG_COUNT", "1")
    .env("GIT_CONFIG_KEY_0", "core.hooksPath")
    .env("GIT_CONFIG_VALUE_0", venue.hooks_dir())
    .output()
    .expect("the wrapper runs");
  assert_eq!(output.status.code(), Some(5), "{}", stderr(&output));
}

#[test]
#[ignore = "integration"]
fn passing_commit_hooks_let_the_commit_through_and_keep_the_other_config_entries() {
  let venue = Venue::new();
  let hooks = venue.worktree.join("repo-hooks");
  let ran = venue.root.path().join("commit-hooks-ran");
  write_executable(
    &hooks.join("pre-commit"),
    &format!(
      "#!/bin/sh\n{{ echo pre-commit; echo \"hooks=$(git config --get core.hooksPath)\"; \
       echo \"name=$(git config --get user.name)\"; }} >> {}\n",
      ran.display()
    ),
  );
  write_executable(
    &hooks.join("commit-msg"),
    &format!("#!/bin/sh\necho \"commit-msg $1\" >> {}\n", ran.display()),
  );
  git(&venue.repo, &["config", "core.hooksPath", "repo-hooks"]);

  venue.stage("commit.txt", "commit\n");
  let mut command = venue.commit_command("both hooks pass");
  command
    .env("GIT_CONFIG_COUNT", "2")
    .env("GIT_CONFIG_KEY_0", "user.name")
    .env("GIT_CONFIG_VALUE_0", "Synthetic Committer")
    .env("GIT_CONFIG_KEY_1", "core.hooksPath")
    .env("GIT_CONFIG_VALUE_1", venue.hooks_dir());
  let output = command.output().expect("git commit runs");
  assert!(output.status.success(), "{}", stderr(&output));
  assert_eq!(venue.head_subject(), "both hooks pass");

  let recorded = fs::read_to_string(&ran).expect("the hooks wrote their record");
  assert!(recorded.contains("pre-commit"), "{recorded}");
  assert!(recorded.contains("hooks=repo-hooks"), "{recorded}");
  assert!(recorded.contains("name=Synthetic Committer"), "{recorded}");
  assert!(recorded.contains("commit-msg "), "{recorded}");
}

#[test]
#[ignore = "integration"]
fn commit_hooks_in_the_default_hooks_directory_are_forwarded() {
  let venue = Venue::new();
  let ran = venue.root.path().join("default-hooks-ran");
  write_executable(
    &venue.repo.join(".git/hooks/pre-commit"),
    &format!("#!/bin/sh\necho pre-commit >> {}\n", ran.display()),
  );
  write_executable(
    &venue.repo.join(".git/hooks/commit-msg"),
    &format!("#!/bin/sh\necho \"commit-msg $1\" >> {}\n", ran.display()),
  );

  venue.stage("commit.txt", "commit\n");
  let output = venue.commit("default hooks run");
  assert!(output.status.success(), "{}", stderr(&output));
  assert_eq!(venue.head_subject(), "default hooks run");
  let recorded = fs::read_to_string(&ran).expect("the hooks wrote their record");
  assert!(recorded.contains("pre-commit"), "{recorded}");
  assert!(recorded.contains("commit-msg "), "{recorded}");
}

#[test]
#[ignore = "integration"]
fn a_commit_without_repository_hooks_passes() {
  let venue = Venue::new();
  venue.stage("commit.txt", "commit\n");
  let output = venue.commit("no hooks");
  assert!(output.status.success(), "{}", stderr(&output));
  assert_eq!(venue.head_subject(), "no hooks");
}

#[test]
#[ignore = "integration"]
fn a_hook_path_that_names_the_wrapper_does_not_loop_for_commit_hooks() {
  let venue = Venue::new();
  git(
    &venue.repo,
    &["config", "core.hooksPath", venue.hooks_dir().to_str().expect("the path is UTF-8")],
  );

  venue.stage("commit.txt", "commit\n");
  let output = venue.commit("through the wrapper path");
  assert!(output.status.success(), "{}", stderr(&output));
  assert_eq!(venue.head_subject(), "through the wrapper path");
}

#[test]
#[ignore = "integration"]
fn an_unknown_or_unsafe_hook_name_fails_closed() {
  let venue = Venue::new();
  for name in ["../evil", "pre-push", "post-checkout", ""] {
    let output = Command::new(env!("CARGO_BIN_EXE_charliebot"))
      .args(["push-guard", "--hook", name])
      .current_dir(&venue.worktree)
      .env("CHARLIEBOT_HOME", &venue.home)
      .env(RUN_TOKEN_ENV, &venue.token)
      .env("GIT_CONFIG_GLOBAL", "/dev/null")
      .env("GIT_CONFIG_NOSYSTEM", "1")
      .output()
      .expect("push-guard runs");
    assert!(!output.status.success(), "{name} was accepted");
    assert!(stderr(&output).contains("forwards only"), "{name}: {}", stderr(&output));
  }

  let output = Command::new(env!("CARGO_BIN_EXE_charliebot"))
    .args(["push-guard", "--hook"])
    .env("CHARLIEBOT_HOME", &venue.home)
    .output()
    .expect("push-guard runs");
  assert_eq!(output.status.code(), Some(2));
}

#[test]
#[ignore = "integration"]
fn a_script_run_refuses_every_commit_before_the_repository_hooks_run() {
  let venue = Venue::new();
  venue.set_task_type(TaskType::ScriptRun);
  let ran = venue.root.path().join("script-run-hook-ran");
  write_executable(
    &venue.repo.join(".git/hooks/pre-commit"),
    &format!("#!/bin/sh\necho ran >> {}\n", ran.display()),
  );
  write_executable(
    &venue.repo.join(".git/hooks/commit-msg"),
    &format!("#!/bin/sh\necho ran >> {}\n", ran.display()),
  );

  let head = venue.worktree_sha();
  venue.stage("commit.txt", "commit\n");
  let output = venue.commit("a script-run commit");
  assert!(!output.status.success(), "the script-run commit was allowed");
  assert!(
    stderr(&output).contains("script-run task must not create commits"),
    "{}",
    stderr(&output)
  );
  assert_eq!(venue.worktree_sha(), head);
  assert!(!ran.exists(), "a repository hook ran for a refused commit");

  let message_file = venue.root.path().join("script-run-message.txt");
  fs::write(&message_file, "a script-run commit\n").expect("the message file is written");
  let output =
    venue.wrapper_command("commit-msg").arg(&message_file).output().expect("the wrapper runs");
  assert!(!output.status.success(), "the script-run commit-msg was allowed");
  assert!(
    stderr(&output).contains("script-run task must not create commits"),
    "{}",
    stderr(&output)
  );
  assert!(!ran.exists(), "a repository hook ran for a refused commit message");
}

#[test]
#[ignore = "integration"]
fn a_script_run_refuses_a_merge_commit() {
  let venue = Venue::new();
  venue.set_task_type(TaskType::ScriptRun);
  git(&venue.worktree, &["switch", "-q", "-c", "side", "main"]);
  fs::write(venue.worktree.join("side.txt"), "side\n").expect("the side file is written");
  git(&venue.worktree, &["add", "side.txt"]);
  git(&venue.worktree, &["commit", "-q", "-m", "side"]);
  git(&venue.worktree, &["switch", "-q", TASK_BRANCH]);

  let head = venue.worktree_sha();
  let output = venue
    .guarded_git(&venue.worktree, &["merge", "-q", "--no-ff", "-m", "a script-run merge", "side"])
    .output()
    .expect("git merge runs");
  assert!(!output.status.success(), "the script-run merge commit was allowed");
  assert!(
    stderr(&output).contains("script-run task must not create commits"),
    "{}",
    stderr(&output)
  );
  assert_eq!(venue.worktree_sha(), head);
}

#[test]
#[ignore = "integration"]
fn a_script_run_commit_in_the_memory_repository_forwards_to_its_own_hook() {
  let venue = Venue::new();
  venue.set_task_type(TaskType::ScriptRun);
  let memory = venue.home.join("memory");
  fs::create_dir_all(&memory).expect("the memory directory is created");
  git(&memory, &["init", "-q", "-b", "main"]);
  git(&memory, &["config", "user.name", "Synthetic"]);
  git(&memory, &["config", "user.email", "synthetic@example.test"]);
  let ran = venue.root.path().join("memory-hook-ran");
  write_executable(
    &memory.join(".git/hooks/pre-commit"),
    &format!("#!/bin/sh\necho memory-pre-commit >> {}\n", ran.display()),
  );
  fs::write(memory.join("note.md"), "memory\n").expect("the memory note is written");
  git(&memory, &["add", "note.md"]);

  let output = venue
    .guarded_git(&memory, &["commit", "-q", "-m", "memory note"])
    .output()
    .expect("git commit runs");
  assert!(output.status.success(), "{}", stderr(&output));
  assert_eq!(git(&memory, &["log", "-1", "--format=%s"]), "memory note");
  assert_eq!(
    fs::read_to_string(&ran).expect("the memory hook wrote its record"),
    "memory-pre-commit\n"
  );
}

#[test]
#[ignore = "integration"]
fn a_quick_edit_commit_passes_and_forwards_the_repository_hook() {
  let venue = Venue::new();
  venue.set_task_type(TaskType::QuickEdit);
  let ran = venue.root.path().join("quick-edit-hook-ran");
  write_executable(
    &venue.repo.join(".git/hooks/pre-commit"),
    &format!("#!/bin/sh\necho ran >> {}\n", ran.display()),
  );

  venue.stage("commit.txt", "commit\n");
  let output = venue.commit("a quick edit");
  assert!(output.status.success(), "{}", stderr(&output));
  assert_eq!(venue.head_subject(), "a quick edit");
  assert_eq!(fs::read_to_string(&ran).expect("the hook wrote its record"), "ran\n");
}

#[test]
#[ignore = "integration"]
fn outbound_push_and_comment_use_the_same_profile() {
  let cli = env!("CARGO_BIN_EXE_charliebot");
  let wrapper = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../runtime/agents/gh_wrapper/gh");
  let secret = "synthetic-credential-0123456789abcdef";
  for (visibility, body) in [
    ("baseline", "plain"),
    ("public", "plain"),
    ("public", secret),
    ("public", "quillstone"),
    ("private", secret),
    ("private", "quillstone"),
    ("unknown", secret),
    ("own-hook", secret),
  ] {
    let venue = Venue::new();
    let bin = venue.home.join("bin");
    write_executable(
      &bin.join("gh"),
      r#"#!/bin/sh
case "$1" in
  api) touch "$CHARLIEBOT_HOME/lookup"; printf '%s\n' "$VISIBILITY" ;;
  pr) touch sent ;;
  *) exit 2 ;;
esac
"#,
    );
    if visibility == "baseline" {
      write_executable(&bin.join("charliebot"), "#!/bin/sh\nexit 0\n");
    } else {
      std::os::unix::fs::symlink(cli, bin.join("charliebot")).unwrap();
      write_executable(
        &venue.hooks_dir().join("pre-push"),
        &format!("#!/bin/sh\nexec '{cli}' push-guard origin https://github.com/example/repo.git\n"),
      );
    }
    if visibility != "unknown" {
      fs::write(venue.home.join("skills_leak_patterns.local.txt"), "quillstone\n").unwrap();
    }
    fs::write(venue.worktree.join("body"), body).unwrap();
    git(&venue.worktree, &["add", "body"]);
    git(&venue.worktree, &["commit", "-qm", "sample"]);
    if visibility == "own-hook" {
      let hooks = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../../dev/git-hooks");
      git(&venue.repo, &["config", "core.hooksPath", hooks.to_str().unwrap()]);
    }
    let mut comment = Command::new(&wrapper);
    comment.current_dir(&venue.worktree).args([
      "pr",
      "comment",
      "12",
      "-R",
      "example/repo",
      "--body-file",
      "body",
    ]);
    let mut push = venue.push_command("origin", &[TASK_BRANCH]);
    let pass = visibility == "private" || body != secret;
    for (kind, command) in [("push", &mut push), ("comment", &mut comment)] {
      if visibility == "own-hook" && kind == "comment" {
        assert!(!venue.home.join("lookup").exists());
        break;
      }
      let start = Instant::now();
      let output = command
        .env("HOME", &venue.home)
        .env("CHARLIEBOT_HOME", &venue.home)
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .env("VISIBILITY", visibility)
        .env("GH_TOKEN", secret)
        .env_remove("CHARLIEBOT_GH_APP_TOKEN_CMD")
        .env_remove("EXTRA_PATTERNS_FILE")
        .output()
        .unwrap();
      if body == "plain" {
        eprintln!("clean {visibility} {kind} including transport {:?}", start.elapsed());
      }
      let err = stderr(&output);
      assert!(!err.contains(secret) && !String::from_utf8_lossy(&output.stdout).contains(secret));
      assert_eq!(output.status.success(), pass, "{visibility} {kind} {err}");
      assert_eq!(
        err.contains("quillstone"),
        visibility == "public" && body == "quillstone",
        "{err}"
      );
      assert_eq!(err.contains("GH_TOKEN"), !pass, "{err}");
      assert_eq!(err.contains("names were not checked"), visibility == "unknown", "{err}");
    }
    assert_eq!(venue.origin_ref(TASK_BRANCH).is_some(), pass);
    assert_eq!(venue.worktree.join("sent").exists(), pass);
  }
}

/// An updated branch publishes none of the destination's base commits again: a base commit that origin already
/// holds, and that the branch's old tip does not, is not scanned after the branch merges it.
#[test]
#[ignore = "integration"]
fn outbound_update_skips_commits_the_destination_holds() {
  let venue = Venue::new();
  let bin = venue.home.join("bin");
  write_executable(&bin.join("gh"), "#!/bin/sh\necho public\n");
  fs::write(venue.home.join("skills_leak_patterns.local.txt"), "quillstone\n").unwrap();
  let url = "https://github.com/example/repo.git";
  git(&venue.repo, &["remote", "set-url", "origin", url]);
  git(&venue.repo, &["config", &format!("url.{}.pushInsteadOf", venue.origin.display()), url]);
  let old = git(&venue.worktree, &["rev-parse", "HEAD"]);
  git(&venue.worktree, &["checkout", "-q", "--detach", "main"]);
  fs::write(venue.worktree.join("upstream.txt"), "upstream\n").unwrap();
  git(&venue.worktree, &["add", "upstream.txt"]);
  git(&venue.worktree, &["commit", "-qm", "quillstone"]);
  let upstream = git(&venue.worktree, &["rev-parse", "HEAD"]);
  git(&venue.repo, &["update-ref", "refs/remotes/origin/main", &upstream]);
  git(&venue.worktree, &["checkout", "-q", TASK_BRANCH]);
  git(&venue.worktree, &["merge", "-q", "--no-edit", &upstream]);
  let new = git(&venue.worktree, &["rev-parse", "HEAD"]);

  let mut child = Command::new(env!("CARGO_BIN_EXE_charliebot"))
    .args(["push-guard", "origin", url])
    .current_dir(&venue.worktree)
    .env("CHARLIEBOT_HOME", &venue.home)
    .env(RUN_TOKEN_ENV, &venue.token)
    .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
    .env_remove("EXTRA_PATTERNS_FILE")
    .stdin(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()
    .unwrap();
  let line = format!("refs/heads/{TASK_BRANCH} {new} refs/heads/{TASK_BRANCH} {old}\n");
  child.stdin.take().unwrap().write_all(line.as_bytes()).unwrap();
  let output = child.wait_with_output().unwrap();

  assert!(output.status.success(), "{}", stderr(&output));
  assert!(!stderr(&output).contains("quillstone"), "{}", stderr(&output));
}

/// The push of a run that is not a repository work run: a fresh clone whose `origin` is a github.com SSH URL, which a
/// stand-in `ssh` serves from the venue's bare origin, with the environment of a run that has the outbound check.
struct Clone {
  venue: Venue,
  dir: PathBuf,
  env: Env,
}

impl Clone {
  fn new() -> Clone {
    let venue = Venue::new();
    let dir = venue.root.path().join("clone");
    git(venue.root.path(), &["clone", "-q", venue.origin.to_str().unwrap(), "clone"]);
    git(&dir, &["config", "user.name", "Synthetic"]);
    git(&dir, &["config", "user.email", "synthetic@example.test"]);
    git(&dir, &["remote", "set-url", "origin", "git@github.com:example/repo.git"]);
    let bin = venue.home.join("bin");
    write_executable(&bin.join("gh"), "#!/bin/sh\necho public\n");
    write_executable(
      &bin.join("ssh"),
      &format!(
        "#!/bin/sh\nfor last; do :; done\nexec ${{last%% *}} '{}'\n",
        venue.origin.display()
      ),
    );
    fs::write(venue.home.join("skills_leak_patterns.local.txt"), "quillstone\n").unwrap();
    let mut env = Env::new();
    outbound_hooks_env::apply(&mut env, &venue.home, Path::new(env!("CARGO_BIN_EXE_charliebot")))
      .expect("the environment builds");
    Clone { venue, dir, env }
  }

  fn git(&self, args: &[&str]) -> Output {
    Command::new("git")
      .arg("-C")
      .arg(&self.dir)
      .args(args)
      .envs(&self.env)
      .env("CHARLIEBOT_HOME", &self.venue.home)
      .env("HOME", &self.venue.home)
      .env("GIT_CONFIG_GLOBAL", "/dev/null")
      .env_remove("GIT_CONFIG_COUNT")
      .env_remove("GIT_CONFIG_NOSYSTEM")
      .env_remove("EXTRA_PATTERNS_FILE")
      .env_remove("CHARLIEBOT_GH_APP_TOKEN_CMD")
      .env("GH_TOKEN", SECRET)
      .env("GIT_SSH_COMMAND", self.venue.home.join("bin/ssh"))
      .env("GIT_SSH_VARIANT", "simple")
      .env("PATH", format!("{}:/usr/bin:/bin", self.venue.home.join("bin").display()))
      .output()
      .expect("git runs")
  }

  fn commit(&self, body: &str) {
    fs::write(self.dir.join("body"), body).unwrap();
    assert!(self.git(&["add", "body"]).status.success());
    let output = self.git(&["commit", "-qm", "sample"]);
    assert!(output.status.success(), "{}", stderr(&output));
  }
}

const SECRET: &str = "synthetic-credential-0123456789abcdef";

#[test]
#[ignore = "integration"]
fn a_run_without_the_work_wrapper_has_its_public_push_checked() {
  let clone = Clone::new();
  let main = clone.venue.origin_ref("main");

  clone.commit(SECRET);
  let output = clone.git(&["push", "-q", "origin", "HEAD:refs/heads/sample"]);
  assert!(!output.status.success());
  assert!(stderr(&output).contains("GH_TOKEN"), "{}", stderr(&output));
  assert!(!stderr(&output).contains(SECRET));
  assert_eq!(clone.venue.origin_ref("sample"), None);
  assert_eq!(clone.venue.origin_ref("main"), main);

  assert!(clone.git(&["reset", "-q", "--hard", "origin/main"]).status.success());
  clone.commit("quillstone");
  let output = clone.git(&["push", "-q", "origin", "HEAD:refs/heads/sample"]);
  assert!(output.status.success(), "{}", stderr(&output));
  assert!(stderr(&output).contains("quillstone"), "{}", stderr(&output));

  assert!(clone.git(&["reset", "-q", "--hard", "origin/main"]).status.success());
  clone.commit("plain");
  assert!(clone.git(&["notes", "--ref=review", "add", "-m", "plain", "HEAD"]).status.success());
  let output = clone.git(&["push", "-q", "origin", "HEAD:refs/heads/main", "refs/notes/review"]);
  assert!(output.status.success(), "{}", stderr(&output));
  assert_eq!(stderr(&output), "");
  assert!(clone.venue.origin_ref("main") != main);
}

#[test]
#[ignore = "integration"]
fn the_repository_keeps_its_own_hooks_in_a_checked_run() {
  let clone = Clone::new();
  let ran = clone.venue.root.path().join("ran");
  let record = |name: &str| format!("#!/bin/sh\necho {name} >> {}\n", ran.display());
  write_executable(&clone.dir.join(".git/hooks/post-checkout"), &record("default-checkout"));
  write_executable(&clone.dir.join(".git/hooks/pre-push"), &record("default-push"));
  assert!(clone.git(&["checkout", "-q", "-b", "side"]).status.success());
  let output = clone.git(&["push", "-q", "origin", "side"]);
  assert!(output.status.success(), "{}", stderr(&output));
  assert_eq!(fs::read_to_string(&ran).unwrap(), "default-checkout\ndefault-push\n");

  fs::remove_file(&ran).unwrap();
  write_executable(&clone.dir.join("own-hooks/post-checkout"), &record("own-checkout"));
  assert!(clone.git(&["config", "core.hooksPath", "own-hooks"]).status.success());
  assert!(clone.git(&["checkout", "-q", "main"]).status.success());
  assert_eq!(fs::read_to_string(&ran).unwrap(), "own-checkout\n");
}

#[test]
#[ignore = "integration"]
fn a_checked_run_preserves_push_to_checkout_and_the_default_update() {
  let clone = Clone::new();
  let target = clone.venue.root.path().join("target");
  let path = target.to_str().unwrap();
  git(&clone.dir, &["clone", "-q", ".", path]);
  git(&target, &["config", "receive.denyCurrentBranch", "updateInstead"]);
  clone.commit("first");
  let push = || clone.git(&["push", "-q", path, "HEAD:main"]);
  let output = push();
  assert!(output.status.success(), "{}", stderr(&output));
  assert_eq!(fs::read_to_string(target.join("body")).unwrap(), "first");

  clone.commit("second");
  fs::write(target.join("body"), "local").unwrap();
  assert!(!push().status.success());
  assert_eq!(fs::read_to_string(target.join("body")).unwrap(), "local");
  let hook = target.join(".git/hooks/push-to-checkout");
  write_executable(&hook, "#!/bin/sh\necho veto >&2\nexit 1\n");
  let output = push();
  assert!(!output.status.success());
  assert!(stderr(&output).contains("veto"), "{}", stderr(&output));
}
