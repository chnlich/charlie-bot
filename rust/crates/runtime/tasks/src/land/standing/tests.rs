use crate::test_fixtures::git;
use std::fs;

use super::missing_from_main;

/// The probe tells the three answers apart: a commit that the target holds, a commit the repository lacks, and a target
/// that does not resolve. Only the last is a probe that cannot answer, so it is an error and not a reason that main
/// lacks the commit.
#[tokio::test]
async fn a_probe_git_cannot_answer_is_an_error_and_not_a_commit_main_lacks() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let repo = root.path();
  git(repo, &["init", "-q", "--initial-branch=main"]);
  fs::write(repo.join("file"), "one").expect("the file is written");
  git(repo, &["add", "."]);
  git(repo, &["commit", "-q", "-m", "one"]);
  let sha = git(repo, &["rev-parse", "HEAD"]);

  assert_eq!(missing_from_main(repo, "main", &sha).await.expect("the probe answers"), None);
  let absent = missing_from_main(repo, "main", &"f".repeat(40)).await.expect("the probe answers");
  assert!(
    absent.is_some_and(|reason| reason.contains("holds no object")),
    "the absent commit is named"
  );
  let unresolved = missing_from_main(repo, "no-such-branch", &sha).await;
  assert!(
    unresolved.is_err(),
    "a target that does not resolve is not a verdict on the commit: {unresolved:?}"
  );
}
