use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::json;

use super::*;

const BRANCH: &str = "feature";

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

fn commit(repo: &Path, file: &str, content: &str) -> String {
  fs::write(repo.join(file), content).expect("the file is written");
  git(repo, &["add", "."]);
  git(repo, &["commit", "-q", "-m", file]);
  git(repo, &["rev-parse", "HEAD"])
}

/// One venue: a bare origin that holds `main`, a checkout on the task branch with one commit past `main`, a profile
/// home whose credentials hold `secret`, and the task's session directory.
struct Venue {
  _root: tempfile::TempDir,
  origin: PathBuf,
  repo: PathBuf,
  home: PathBuf,
  session_dir: PathBuf,
  main_tip: String,
}

impl Venue {
  fn new(secret: &str) -> Venue {
    let root = tempfile::tempdir().expect("temporary directory is available");
    let origin = root.path().join("origin.git");
    fs::create_dir(&origin).expect("the origin directory is created");
    git(&origin, &["init", "-q", "--bare", "--initial-branch=main"]);
    let repo = root.path().join("repo");
    fs::create_dir(&repo).expect("the repository directory is created");
    git(&repo, &["init", "-q", "-b", "main"]);
    let main_tip = commit(&repo, "tracked.txt", "base\n");
    git(&repo, &["remote", "add", "origin", origin.to_str().expect("the path is UTF-8")]);
    git(&repo, &["push", "-q", "-u", "origin", "main"]);
    git(&repo, &["switch", "-q", "-c", BRANCH]);
    commit(&repo, "feature.txt", "feature\n");
    let home = root.path().join("home");
    fs::create_dir(&home).expect("the profile home is created");
    fs::write(home.join("credentials.yaml"), format!("planted:\n  api_key: {secret}\n"))
      .expect("the credentials file is written");
    let session_dir = root.path().join("session");
    fs::create_dir(&session_dir).expect("the session directory is created");
    Venue { _root: root, origin, repo, home, session_dir, main_tip }
  }

  fn ctx(&self) -> TaskLanding {
    TaskLanding {
      session_id: "synthetic-task".to_string(),
      repo: "synthetic/synthetic".to_string(),
      origin_on_github: false,
      charliebot_repo: None,
      status_api: String::new(),
      worktree: self.repo.clone(),
      repo_path: self.repo.clone(),
      base_branch: "origin/main".to_string(),
      branch_name: BRANCH.to_string(),
      session_dir: self.session_dir.clone(),
      queue_program: PathBuf::from("charliebot"),
      queue_wait: crate::land_queue::merge::QueueWait::WAKE,
      session_cgroup: crate::land_queue::wake_cgroup::test_config(self._root.path()),
    }
  }

  fn work_run(&self) -> RunRecord {
    serde_json::from_value(json!({
      "id": "work-run",
      "session_id": "synthetic-task",
      "kind": "work",
      "repo_path": self.repo.display().to_string(),
      "base_branch": "origin/main",
      "branch_name": BRANCH,
      "worktree_path": self.repo.display().to_string(),
    }))
    .expect("the run record parses")
  }

  fn origin_ref(&self, branch: &str) -> Option<String> {
    let listed = git(
      &self.origin,
      &["for-each-ref", "--format=%(objectname)", &format!("refs/heads/{branch}")],
    );
    (!listed.is_empty()).then_some(listed)
  }

  async fn refusal(&self) -> String {
    let (approved, reason) =
      approved_branch(&self.work_run(), &self.session_dir).await.expect("the check runs");
    assert_eq!(approved, None, "the delivery is refused");
    assert!(reason.starts_with("the task spec declares branch delivery, and "), "{reason}");
    reason
  }
}

#[tokio::test]
#[ignore = "integration"]
async fn publishing_pushes_the_task_branch_records_the_approval_and_leaves_the_base() {
  let venue = Venue::new("fake-branch-delivery-value-0001");
  let head = git(&venue.repo, &["rev-parse", "HEAD"]);

  let record = publish(&venue.ctx(), &venue.home, None).await.expect("the branch is published");

  assert_eq!(record.state, land::STATE_APPROVED_NOT_LANDED);
  assert_eq!(
    (record.sha.as_str(), record.base.as_str(), record.pushed_at.as_deref()),
    (head.as_str(), "main", None)
  );
  assert_eq!(venue.origin_ref(BRANCH), Some(head.clone()), "origin holds the reviewed branch");
  assert_eq!(
    venue.origin_ref("main"),
    Some(venue.main_tip.clone()),
    "the base branch does not move"
  );
  assert_eq!(
    land::read_landing_record(&venue.session_dir).expect("the record reads"),
    Some(record.clone())
  );
  assert!(!land::is_landed(&record.state), "an approval is not a landing");
  assert_eq!(
    land::LandState::try_from(record.state.as_str()).expect("the state parses").exit_code(),
    0
  );

  // The completion side reads git and the record only, so a second read, as a restart's replay makes, agrees.
  for _ in 0..2 {
    let (approved, reason) =
      approved_branch(&venue.work_run(), &venue.session_dir).await.expect("the check runs");
    assert_eq!(
      approved,
      Some((format!("origin/{BRANCH}"), head.clone(), venue.repo.display().to_string())),
      "{reason}"
    );
  }
}

#[tokio::test]
#[ignore = "integration"]
async fn a_review_fix_published_by_a_second_call_replaces_the_approved_commit() {
  let venue = Venue::new("fake-branch-delivery-value-0002");
  publish(&venue.ctx(), &venue.home, None).await.expect("the first head is published");
  let fixed = commit(&venue.repo, "fix.txt", "fix\n");

  let stale = venue.refusal().await;
  assert!(
    stale.contains("moved to") && stale.contains(&fixed),
    "the refusal names the unapproved tip: {stale}"
  );

  let record = publish(&venue.ctx(), &venue.home, None).await.expect("the fixed head is published");
  assert_eq!(record.sha, fixed);
  assert_eq!(venue.origin_ref(BRANCH), Some(fixed.clone()));
  let (approved, _) =
    approved_branch(&venue.work_run(), &venue.session_dir).await.expect("the check runs");
  assert_eq!(approved.map(|(_, commit, _)| commit), Some(fixed));
}

#[tokio::test]
#[ignore = "integration"]
async fn uncommitted_tracked_changes_refuse_the_delivery_before_any_push() {
  let venue = Venue::new("fake-branch-delivery-value-0003");
  fs::write(venue.repo.join("tracked.txt"), "edited\n").expect("the tracked file is edited");

  let error = publish(&venue.ctx(), &venue.home, None).await.expect_err("the worktree is dirty");

  assert!(format!("{error:#}").contains("uncommitted changes"), "{error:#}");
  assert_eq!(venue.origin_ref(BRANCH), None, "nothing is pushed");
  assert_eq!(land::read_landing_record(&venue.session_dir).expect("the record reads"), None);
}

#[tokio::test]
#[ignore = "integration"]
async fn a_credential_value_in_the_diff_refuses_the_delivery_before_any_push() {
  const SECRET: &str = "fake-branch-delivery-value-0004";
  let venue = Venue::new(SECRET);
  commit(&venue.repo, "notes.txt", &format!("the key is {SECRET}\n"));

  let error = publish(&venue.ctx(), &venue.home, None).await.expect_err("the diff holds the value");

  assert!(!format!("{error:#}").contains(SECRET), "the refusal never prints the value");
  assert_eq!(venue.origin_ref(BRANCH), None, "nothing is pushed");
  assert_eq!(land::read_landing_record(&venue.session_dir).expect("the record reads"), None);
}

#[tokio::test]
#[ignore = "integration"]
async fn a_delivery_without_an_approval_record_does_not_complete() {
  let venue = Venue::new("fake-branch-delivery-value-0005");
  git(&venue.repo, &["push", "-q", "origin", BRANCH]);

  let reason = venue.refusal().await;

  assert!(
    reason.contains("holds no approval record"),
    "a pushed branch alone is no approval: {reason}"
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn a_record_of_another_state_or_an_unpublished_commit_does_not_complete() {
  let venue = Venue::new("fake-branch-delivery-value-0006");
  let head = git(&venue.repo, &["rev-parse", "HEAD"]);
  let mut record = LandingRecord {
    approved_sha: None,
    state: land::STATE_WAITING.to_string(),
    repo: "synthetic/synthetic".to_string(),
    base: "main".to_string(),
    sha: head.clone(),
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
  };
  land::write_landing_record(&venue.session_dir, &record).expect("the record is written");
  let waiting = venue.refusal().await;
  assert!(waiting.contains("the landing record holds state waiting"), "{waiting}");

  // The record names the commit as approved, but origin never received the branch.
  record.state = land::STATE_APPROVED_NOT_LANDED.to_string();
  land::write_landing_record(&venue.session_dir, &record).expect("the record is written");
  let unpublished = venue.refusal().await;
  assert!(
    unpublished.contains(&format!("the approved commit {head} does not verify on origin/{BRANCH}")),
    "{unpublished}"
  );
}

/// A review of a work run that made no commit (INC-344, INC-345): the assigned branch sits at `main` with nothing past
/// it, so the check reports that no commit was made, not that the review lacks an approval record.
#[tokio::test]
#[ignore = "integration"]
async fn a_delivery_whose_work_made_no_commit_names_the_missing_commit() {
  let venue = Venue::new("fake-branch-delivery-value-0007");
  git(&venue.repo, &["switch", "-q", "-c", "empty", "main"]);
  let mut work = venue.work_run();
  work.branch_name = Some("empty".to_string());

  let (approved, reason) =
    approved_branch(&work, &venue.session_dir).await.expect("the check runs");

  assert_eq!(approved, None);
  assert!(
    reason.contains("made no commit on empty"),
    "the reason names the missing commit: {reason}"
  );
  assert!(
    !reason.contains("holds no approval record"),
    "a no-commit run is not an approval gap: {reason}"
  );
}

/// INC-352: the pull request squash-merged the reviewed branch into a new commit of the base, and GitHub deleted the
/// task branch from origin. The approved commit is then on the base only as a patch-equivalent commit, and the
/// delivery still completes, naming that commit.
#[tokio::test]
#[ignore = "integration"]
async fn a_branch_delivery_squash_merged_by_its_pull_request_completes_on_the_base() {
  let venue = Venue::new("fake-branch-delivery-value-0008");
  let head = publish(&venue.ctx(), &venue.home, None).await.expect("the branch is published").sha;
  git(&venue.repo, &["switch", "-q", "main"]);
  git(&venue.repo, &["merge", "-q", "--squash", BRANCH]);
  git(&venue.repo, &["commit", "-q", "-m", "feature (#344)"]);
  let merged = git(&venue.repo, &["rev-parse", "HEAD"]);
  git(&venue.repo, &["push", "-q", "origin", "main"]);
  git(&venue.repo, &["push", "-q", "origin", "--delete", BRANCH]);
  assert_eq!(venue.origin_ref(BRANCH), None, "GitHub deleted the task branch");

  let (approved, reason) =
    approved_branch(&venue.work_run(), &venue.session_dir).await.expect("the check runs");

  assert_eq!(
    approved,
    Some((format!("origin/{BRANCH}"), head, venue.repo.display().to_string())),
    "{reason}"
  );
  assert!(
    reason.contains(&format!("is on origin/main as {merged}")),
    "the reason names the merge commit: {reason}"
  );
}

/// INC-352 with a branch of two commits: the pull request squash-merged them into one commit of the base. No single
/// commit of the branch has that patch, so the whole change from the branch's creation to its tip is matched instead.
#[tokio::test]
#[ignore = "integration"]
async fn a_multi_commit_branch_squash_merged_by_its_pull_request_completes_on_the_base() {
  let venue = Venue::new("fake-branch-delivery-value-0010");
  commit(&venue.repo, "second.txt", "two\n");
  let head = publish(&venue.ctx(), &venue.home, None).await.expect("the branch is published").sha;
  git(&venue.repo, &["switch", "-q", "main"]);
  git(&venue.repo, &["merge", "-q", "--squash", BRANCH]);
  git(&venue.repo, &["commit", "-q", "-m", "feature (#345)"]);
  let merged = git(&venue.repo, &["rev-parse", "HEAD"]);
  git(&venue.repo, &["push", "-q", "origin", "main"]);
  git(&venue.repo, &["push", "-q", "origin", "--delete", BRANCH]);

  let (approved, reason) =
    approved_branch(&venue.work_run(), &venue.session_dir).await.expect("the check runs");

  assert_eq!(
    approved,
    Some((format!("origin/{BRANCH}"), head, venue.repo.display().to_string())),
    "{reason}"
  );
  assert!(
    reason.contains(&format!("is on origin/main as {merged}")),
    "the reason names the merge commit: {reason}"
  );
}

/// A base that holds only the first commit's change of a two-commit branch does not deliver the branch: no base commit
/// holds the whole change, and the second commit's change is missing from the base.
#[tokio::test]
#[ignore = "integration"]
async fn a_multi_commit_branch_partly_on_the_base_stays_blocked() {
  let venue = Venue::new("fake-branch-delivery-value-0011");
  commit(&venue.repo, "second.txt", "two\n");
  publish(&venue.ctx(), &venue.home, None).await.expect("the branch is published");
  git(&venue.repo, &["switch", "-q", "main"]);
  git(&venue.repo, &["merge", "-q", "--squash", &format!("{BRANCH}~1")]);
  git(&venue.repo, &["commit", "-q", "-m", "first commit only (#346)"]);
  git(&venue.repo, &["push", "-q", "origin", "main"]);
  git(&venue.repo, &["push", "-q", "origin", "--delete", BRANCH]);

  let reason = venue.refusal().await;

  assert!(reason.contains("and it is not on origin/main"), "{reason}");
}

/// The delivery stays blocked when the task branch is gone from origin and the approved commit is not on the base.
#[tokio::test]
#[ignore = "integration"]
async fn a_branch_delivery_whose_branch_is_gone_and_whose_commit_is_not_on_the_base_stays_blocked()
{
  let venue = Venue::new("fake-branch-delivery-value-0009");
  let head = publish(&venue.ctx(), &venue.home, None).await.expect("the branch is published").sha;
  git(&venue.repo, &["push", "-q", "origin", "--delete", BRANCH]);

  let reason = venue.refusal().await;

  assert!(
    reason.contains(&format!("the approved commit {head} does not verify on origin/{BRANCH}")),
    "{reason}"
  );
  assert!(reason.contains("and it is not on origin/main"), "the base is checked too: {reason}");
}

/// A head that moved after the review run's first review recorded its start is recorded for a new review before the
/// push: the delivery publishes only the head the review saw, and the record names the moved head and the start.
#[tokio::test]
#[ignore = "integration"]
async fn a_head_that_moved_after_the_review_started_is_recorded_for_review_before_the_push() {
  let venue = Venue::new("fake-branch-delivery-value-0012");
  let reviewed = git(&venue.repo, &["rev-parse", "HEAD"]);
  let moved = commit(&venue.repo, "late.txt", "late\n");
  let start = ReviewStart { run_id: "review-run".to_string(), sha: reviewed.clone() };

  let record = publish(&venue.ctx(), &venue.home, Some(&start))
    .await
    .expect("the moved head is recorded for review");

  assert_eq!(record.state, land::STATE_REVIEW_NEEDED, "{record:?}");
  assert_eq!(record.sha, moved, "the record names the moved head");
  let text = record.error.as_deref().unwrap_or_default();
  assert!(text.contains(&reviewed), "the record names the review start: {text}");
  assert_eq!(venue.origin_ref(BRANCH), None, "nothing is pushed");
  assert_eq!(
    land::read_landing_record(&venue.session_dir).expect("the record reads"),
    Some(record)
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn approved_inherited_tip_still_counts_after_merge() -> anyhow::Result<()> {
  let venue = Venue::new("synthetic-inherited-secret");
  let parent = "charliebot/task-parent";
  git(&venue.repo, &["branch", "-m", parent]);
  git(&venue.repo, &["switch", "-c", BRANCH, parent]);
  let record = publish(&venue.ctx(), &venue.home, None).await?;
  git(&venue.repo, &["push", "origin", "HEAD:main"]);
  git(&venue.repo, &["push", "origin", "--delete", BRANCH]);
  let (approval, reason) = approved_branch(&venue.work_run(), &venue.session_dir).await?;
  assert_eq!(approval.map(|(_, sha, _)| sha), Some(record.sha), "{reason}");
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn merged_work_without_a_record_replays_on_the_published_base() -> anyhow::Result<()> {
  use charliebot_store::metadata::{TaskProfile, TaskSpec, TaskType};
  let venue = Venue::new("synthetic-merged-secret");
  let work = venue.work_run();
  let mut meta = SessionMetadata::new("task", "Task", TaskProfile::Worker);
  meta.task = Some(TaskSpec {
    task_type: Some(TaskType::Implement),
    goal: "## Delivery\n- branch\n".into(),
    repo_path: work.repo_path.clone(),
    ..TaskSpec::default()
  });
  git(&venue.repo, &["push", "origin", "HEAD:main"]);
  let (approval, reason) = approved_branch(&work, &venue.session_dir).await?;
  let (branch, sha, repo) = approval.unwrap_or_else(|| panic!("{reason}"));
  assert_eq!(branch, "origin/main");
  assert_eq!(Some(sha.clone()), venue.origin_ref("main"));
  let runs = [work];
  assert!(!claim_published(&meta, &runs, None, &venue.repo, "origin/other", &sha).await.0);
  assert!(claim_published(&meta, &runs, None, Path::new(&repo), &branch, &sha).await.0);
  let extra = commit(&venue.repo, "extra", "unpublished");
  assert!(!claim_published(&meta, &runs, None, &venue.repo, &branch, &extra).await.0);
  assert!(venue.refusal().await.contains("holds no approval record"));
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_fast_forward_onto_a_newer_base_without_a_record_makes_no_commit() {
  let venue = Venue::new("synthetic-forwarded-secret");
  git(&venue.repo, &["switch", "-q", "-c", "empty", "main"]);
  git(&venue.repo, &["switch", "-q", "main"]);
  commit(&venue.repo, "moved.txt", "moved\n");
  git(&venue.repo, &["push", "-q", "origin", "main"]);
  git(&venue.repo, &["switch", "-q", "empty"]);
  git(&venue.repo, &["merge", "-q", "--ff-only", "main"]);
  let mut work = venue.work_run();
  work.branch_name = Some("empty".to_string());

  let (approved, reason) =
    approved_branch(&work, &venue.session_dir).await.expect("the check runs");

  assert_eq!(approved, None, "{reason}");
  assert!(reason.contains("made no commit on empty"), "{reason}");
}
