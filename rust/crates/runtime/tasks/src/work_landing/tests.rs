use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use charliebot_store::run_records::RunRecord;
use serde_json::json;

use super::landing_for_work;
use crate::land::{LandingRecord, STATE_LANDED, now_rfc3339, write_landing_record};
use crate::land_queue::wake_cgroup::test_config;

fn git(dir: &Path, args: &[&str]) -> String {
  let output = Command::new("git")
    .arg("-C")
    .arg(dir)
    .args(["-c", "user.name=Synthetic", "-c", "user.email=synthetic@example.test"])
    .args(args)
    .env("GIT_CONFIG_GLOBAL", "/dev/null")
    .env("GIT_CONFIG_NOSYSTEM", "1")
    .output()
    .expect("git runs");
  assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
  String::from_utf8(output.stdout).expect("git prints UTF-8").trim().to_string()
}

fn commit(repo: &Path, file: &str, content: &str) {
  fs::write(repo.join(file), content).expect("the file is written");
  git(repo, &["add", "."]);
  git(repo, &["commit", "-q", "-m", file]);
}

/// The lost-commit case of a work run (INC-258): `main` is published, the assigned branch `feature` was created at
/// `main` and got no commit, and the worktree moved to `trial` and committed there. The assigned branch adds nothing,
/// so the refusal must say where the commit went, not report a plain "no commit".
#[ignore = "integration"]
#[tokio::test]
async fn a_work_run_that_committed_on_another_branch_names_that_branch() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let origin = root.path().join("origin.git");
  fs::create_dir(&origin).expect("the origin directory is created");
  git(&origin, &["init", "-q", "--bare", "--initial-branch=main"]);
  let repo = root.path().join("repo");
  fs::create_dir(&repo).expect("the repository directory is created");
  git(&repo, &["init", "-q", "-b", "main"]);
  commit(&repo, "tracked.txt", "base\n");
  git(&repo, &["remote", "add", "origin", origin.to_str().expect("the path is UTF-8")]);
  git(&repo, &["push", "-q", "-u", "origin", "main"]);
  git(&repo, &["switch", "-q", "-c", "feature"]);
  git(&repo, &["switch", "-q", "-c", "trial"]);
  commit(&repo, "moved.txt", "moved\n");
  let session_dir = root.path().join("session");
  fs::create_dir(&session_dir).expect("the session directory is created");
  let work: RunRecord = serde_json::from_value(json!({
    "id": "work-run",
    "session_id": "synthetic-task",
    "kind": "work",
    "repo_path": repo.display().to_string(),
    "base_branch": "origin/main",
    "branch_name": "feature",
    "worktree_path": repo.display().to_string(),
  }))
  .expect("the run record parses");

  let landing =
    landing_for_work(&work, &session_dir, &test_config(root.path())).await.expect("the check runs");

  assert_eq!(landing.delivered, None);
  assert_eq!(landing.on_main, None, "the branch's commit is not on main");
  assert!(
    landing.reason.contains("branch trial"),
    "the refusal names the branch that holds the commit: {}",
    landing.reason
  );
  assert!(
    landing.reason.contains("assigned branch feature"),
    "the refusal names the assigned branch: {}",
    landing.reason
  );
}

const GITHUB_ORIGIN: &str = "https://github.com/synthetic/synthetic.git";

/// A repository whose origin reads as a GitHub repository, since a landing names its repository by the origin URL. The
/// URL is rewritten to a bare repository in `root`, so fetches stay local. `main` holds one commit. Each test publishes
/// the refs it needs with `publish`.
fn github_repo(root: &Path) -> PathBuf {
  let origin = root.join("origin.git");
  fs::create_dir(&origin).expect("the origin directory is created");
  git(&origin, &["init", "-q", "--bare", "--initial-branch=main"]);
  let repo = root.join("repo");
  fs::create_dir(&repo).expect("the repository directory is created");
  git(&repo, &["init", "-q", "-b", "main"]);
  // Auto maintenance after a commit or a fetch starts a git process that no test here needs.
  git(&repo, &["config", "maintenance.auto", "false"]);
  commit(&repo, "base.txt", "base\n");
  git(&repo, &["remote", "add", "origin", GITHUB_ORIGIN]);
  let rewrite = format!("url.{}.insteadOf", origin.display());
  git(&repo, &["config", rewrite.as_str(), GITHUB_ORIGIN]);
  repo
}

/// Commits `inherited.txt` on a new task branch `charliebot/task-parent`, one commit past main. HEAD stays on the task
/// branch.
fn add_task_branch(repo: &Path) {
  git(repo, &["switch", "-q", "-c", "charliebot/task-parent"]);
  commit(repo, "inherited.txt", "inherited\n");
}

/// Publishes `main` and the named branches: origin takes their refs and the repository's remote-tracking refs follow.
/// origin reads the repository's objects through its alternates file, so no push runs and no objects move.
fn publish(repo: &Path, branches: &[&str]) {
  let origin = repo.parent().expect("the repository sits in the fixture root").join("origin.git");
  fs::write(
    origin.join("objects/info/alternates"),
    repo.join(".git/objects").display().to_string(),
  )
  .expect("the alternates file is written");
  let names: Vec<&str> = std::iter::once("main").chain(branches.iter().copied()).collect();
  let mut rev_parse = vec!["rev-parse"];
  rev_parse.extend_from_slice(&names);
  let shas = git(repo, &rev_parse);
  for (name, sha) in names.iter().zip(shas.lines()) {
    git(&origin, &["update-ref", &format!("refs/heads/{name}"), sha]);
    git(repo, &["update-ref", &format!("refs/remotes/origin/{name}"), sha]);
  }
}

/// The work run of a continuation whose assigned branch starts from the published task branch and adds no commit, the
/// state a work run leaves when it does nothing.
fn continuation_work_run(repo: &Path) -> RunRecord {
  git(repo, &["branch", "charliebot/task-continuation", "origin/charliebot/task-parent"]);
  work_run_on(repo, "charliebot/task-continuation")
}

fn work_run_on(repo: &Path, branch: &str) -> RunRecord {
  serde_json::from_value(json!({
    "id": "work-run",
    "session_id": "synthetic-task",
    "kind": "work",
    "repo_path": repo.display().to_string(),
    "base_branch": "origin/main",
    "branch_name": branch,
    "worktree_path": repo.display().to_string(),
  }))
  .expect("the run record parses")
}

fn landed_record(sha: &str) -> LandingRecord {
  LandingRecord {
    approved_sha: None,
    state: STATE_LANDED.to_string(),
    repo: "synthetic/synthetic".to_string(),
    base: "main".to_string(),
    sha: sha.to_string(),
    pr_url: None,
    checks: Vec::new(),
    head_pushed_at: None,
    pushed_at: None,
    rebase_retries: 0,
    queue_ref: None,
    base_before: None,
    fix_rounds: 0,
    prior_write: None,
    new_failures: None,
    screenshot_check: None,
    error: None,
  }
}

/// The review's landing of the task branch's inherited commit: main takes it as a patch (a new sha), and the session's
/// record names the landed sha. Returns that sha.
fn land_inherited_commit(repo: &Path, session_dir: &Path) -> String {
  git(repo, &["switch", "-q", "main"]);
  git(repo, &["cherry-pick", "charliebot/task-parent"]);
  let landed = git(repo, &["rev-parse", "HEAD"]);
  write_landing_record(session_dir, &landed_record(&landed))
    .expect("the landing record is written");
  landed
}

/// A continuation that adds no commit of its own, but whose task branch holds an inherited commit: the review landed
/// that commit on main, so the work is delivered at the sha main holds.
#[ignore = "integration"]
#[tokio::test]
async fn a_continuation_that_adds_no_commit_delivers_the_inherited_commit_the_review_landed() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let repo = github_repo(root.path());
  add_task_branch(&repo);
  let session_dir = root.path().join("session");
  fs::create_dir(&session_dir).expect("the session directory is created");
  let landed = land_inherited_commit(&repo, &session_dir);
  publish(&repo, &["charliebot/task-parent"]);
  let work = continuation_work_run(&repo);

  let landing =
    landing_for_work(&work, &session_dir, &test_config(root.path())).await.expect("the check runs");

  assert_eq!(
    landing.delivered.as_ref().map(|(_, commit, _)| commit.as_str()),
    Some(landed.as_str()),
    "the landed commit is delivered: {}",
    landing.reason
  );
  assert_eq!(landing.on_main.as_deref(), Some(landed.as_str()));
}

/// A branch from main that adds no commit is delivered by a landing record that main holds: the record decides, and the
/// branch's own commits do not count against it.
#[ignore = "integration"]
#[tokio::test]
async fn a_branch_from_main_that_adds_no_commit_is_delivered_by_a_landed_record_on_main() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let repo = github_repo(root.path());
  publish(&repo, &[]);
  git(&repo, &["branch", "charliebot/task-empty", "origin/main"]);
  let work = work_run_on(&repo, "charliebot/task-empty");
  let session_dir = root.path().join("session");
  fs::create_dir(&session_dir).expect("the session directory is created");
  let main = git(&repo, &["rev-parse", "origin/main"]);
  write_landing_record(&session_dir, &landed_record(&main)).expect("the landing record is written");

  let landing =
    landing_for_work(&work, &session_dir, &test_config(root.path())).await.expect("the check runs");

  assert_eq!(
    landing.delivered.as_ref().map(|(_, commit, _)| commit.as_str()),
    Some(main.as_str()),
    "the recorded commit is delivered: {}",
    landing.reason
  );
}

/// A landing that rebased the work branch and put the run's commit on main: the landing reset the branch onto its own
/// rebased commit, so the run's commit drops out of the branch's reflog and the branch tip is a commit the run did not
/// make. The record names the commit main holds, and that record delivers the work whatever the tip is.
#[ignore = "integration"]
#[tokio::test]
async fn a_landed_record_delivers_a_work_branch_that_a_landing_reset_onto_a_rebased_commit() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let repo = github_repo(root.path());
  publish(&repo, &[]);
  git(&repo, &["switch", "-q", "-c", "charliebot/task-rebased"]);
  commit(&repo, "run.txt", "run\n");
  let run_commit = git(&repo, &["rev-parse", "HEAD"]);
  git(&repo, &["switch", "-q", "-c", "landing-rebase", "main"]);
  commit(&repo, "run.txt", "run, rebased\n");
  let rebased = git(&repo, &["rev-parse", "HEAD"]);
  git(&repo, &["switch", "-q", "charliebot/task-rebased"]);
  git(&repo, &["reset", "-q", "--hard", &rebased]);
  git(&repo, &["switch", "-q", "main"]);
  git(&repo, &["cherry-pick", &run_commit]);
  let landed = git(&repo, &["rev-parse", "HEAD"]);
  publish(&repo, &["charliebot/task-rebased"]);
  let work = work_run_on(&repo, "charliebot/task-rebased");
  let session_dir = root.path().join("session");
  fs::create_dir(&session_dir).expect("the session directory is created");
  // The landing moved the branch before its write.
  let record = LandingRecord { pushed_at: Some(now_rfc3339()), ..landed_record(&landed) };
  write_landing_record(&session_dir, &record).expect("the landing record is written");

  let landing =
    landing_for_work(&work, &session_dir, &test_config(root.path())).await.expect("the check runs");

  assert_eq!(
    landing.delivered.as_ref().map(|(_, commit, _)| commit.as_str()),
    Some(landed.as_str()),
    "the recorded commit is delivered: {}",
    landing.reason
  );
  assert_eq!(landing.on_main.as_deref(), Some(landed.as_str()));
}

/// Commits an empty commit dated after any write a test records: the reflog dates an entry by the committer date.
fn commit_later(repo: &Path) {
  let output = Command::new("git")
    .arg("-C")
    .arg(repo)
    .args(["-c", "user.name=Synthetic", "-c", "user.email=synthetic@example.test"])
    .args(["commit", "-q", "--allow-empty", "-m", "follow-up"])
    .env("GIT_COMMITTER_DATE", "@4000000000 +0000")
    .env("GIT_CONFIG_GLOBAL", "/dev/null")
    .env("GIT_CONFIG_NOSYSTEM", "1")
    .output()
    .expect("git runs");
  assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
}

/// Lands one commit of a work branch, runs `after` in the repository, and returns the delivery check of the branch with
/// the landed sha.
async fn check_after_landing(after: impl FnOnce(&Path)) -> (super::WorkLanding, String) {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let repo = github_repo(root.path());
  publish(&repo, &[]);
  git(&repo, &["switch", "-q", "-c", "charliebot/task-followup"]);
  commit(&repo, "run.txt", "run\n");
  let landed = git(&repo, &["rev-parse", "HEAD"]);
  git(&repo, &["update-ref", "refs/heads/main", &landed]);
  publish(&repo, &[]);
  let session_dir = root.path().join("session");
  fs::create_dir(&session_dir).expect("the session directory is created");
  let record = LandingRecord { pushed_at: Some(now_rfc3339()), ..landed_record(&landed) };
  write_landing_record(&session_dir, &record).expect("the landing record is written");
  after(&repo);
  let work = work_run_on(&repo, "charliebot/task-followup");

  let landing =
    landing_for_work(&work, &session_dir, &test_config(root.path())).await.expect("the check runs");
  (landing, landed)
}

/// The task landed one commit, and a later run committed on the branch without landing: the record's commit is on main,
/// but the later commit is not, so the work is not delivered.
#[ignore = "integration"]
#[tokio::test]
async fn a_commit_made_after_the_landing_refuses_the_landed_record() {
  let (landing, landed) = check_after_landing(commit_later).await;

  assert_eq!(landing.delivered, None, "the later commit is not landed");
  assert_eq!(landing.on_main.as_deref(), Some(landed.as_str()));
}

#[ignore = "integration"]
#[tokio::test]
async fn a_commit_made_after_the_landing_and_reset_away_does_not_refuse_it() {
  let (landing, _) = check_after_landing(|repo| {
    commit_later(repo);
    git(repo, &["reset", "-q", "--hard", "HEAD~1"]);
  })
  .await;

  assert!(landing.delivered.is_some(), "{}", landing.reason);
}

#[ignore = "integration"]
#[tokio::test]
async fn a_commit_made_after_the_landing_on_a_second_branch_refuses_it() {
  let (landing, _) = check_after_landing(|repo| {
    git(repo, &["switch", "-q", "-c", "charliebot/task-second"]);
    commit_later(repo);
  })
  .await;

  assert_eq!(landing.delivered, None, "{}", landing.reason);
}

/// A continuation whose inherited commit the review never landed is refused: the work is not on main, so it is not
/// delivered.
#[ignore = "integration"]
#[tokio::test]
async fn a_continuation_whose_review_recorded_no_landing_is_refused() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let repo = github_repo(root.path());
  add_task_branch(&repo);
  publish(&repo, &["charliebot/task-parent"]);
  let work = continuation_work_run(&repo);
  let session_dir = root.path().join("session");
  fs::create_dir(&session_dir).expect("the session directory is created");

  let landing =
    landing_for_work(&work, &session_dir, &test_config(root.path())).await.expect("the check runs");

  assert_eq!(landing.delivered, None);
  assert!(
    landing.reason.contains("holds no landing record"),
    "the refusal names the missing record: {}",
    landing.reason
  );
}

/// A branch cut from an older main commit that is reset onto a newer main commit adds no commit of its own. The newer
/// main commit is on main, but the run did not make it, so the run is not delivered.
#[ignore = "integration"]
#[tokio::test]
async fn a_branch_reset_onto_a_newer_main_commit_is_refused_as_making_no_commit() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let repo = github_repo(root.path());
  publish(&repo, &[]);
  git(&repo, &["branch", "charliebot/task-reset", "origin/main"]);
  commit(&repo, "moved.txt", "moved\n");
  publish(&repo, &[]);
  git(&repo, &["branch", "-f", "charliebot/task-reset", "origin/main"]);
  let work = work_run_on(&repo, "charliebot/task-reset");
  let session_dir = root.path().join("session");
  fs::create_dir(&session_dir).expect("the session directory is created");

  let landing =
    landing_for_work(&work, &session_dir, &test_config(root.path())).await.expect("the check runs");

  assert_eq!(landing.delivered, None);
  assert_eq!(landing.on_main, None, "the newer main commit is not the run's landing");
  assert!(
    landing.reason.contains("made no commit on charliebot/task-reset"),
    "the refusal: {}",
    landing.reason
  );
}

/// A branch cut from an older main commit that is rebased onto a newer main commit adds no commit of its own: the rebase
/// fast-forwards it, so its tip is the newer main commit.
#[ignore = "integration"]
#[tokio::test]
async fn a_branch_rebased_onto_a_newer_main_commit_is_refused_as_making_no_commit() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let repo = github_repo(root.path());
  publish(&repo, &[]);
  git(&repo, &["branch", "charliebot/task-rebase", "origin/main"]);
  commit(&repo, "moved.txt", "moved\n");
  publish(&repo, &[]);
  git(&repo, &["switch", "-q", "charliebot/task-rebase"]);
  git(&repo, &["rebase", "-q", "origin/main"]);
  git(&repo, &["switch", "-q", "main"]);
  let work = work_run_on(&repo, "charliebot/task-rebase");
  let session_dir = root.path().join("session");
  fs::create_dir(&session_dir).expect("the session directory is created");

  let landing =
    landing_for_work(&work, &session_dir, &test_config(root.path())).await.expect("the check runs");

  assert_eq!(landing.delivered, None);
  assert_eq!(landing.on_main, None, "the newer main commit is not the run's landing");
  assert!(
    landing.reason.contains("made no commit on charliebot/task-rebase"),
    "the refusal: {}",
    landing.reason
  );
}
