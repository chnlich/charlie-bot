use std::fs;
use std::path::Path;
use std::process::Command;

use charliebot_store::run_records::RunRecord;
use serde_json::json;

use super::landing_for_work;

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

  let landing = landing_for_work(&work, &session_dir).await.expect("the check runs");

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
