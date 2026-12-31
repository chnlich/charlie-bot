//! Tests of the worktree archive that runs before a task worktree is removed.
//!
//! Each test builds a real repository and a real `git worktree` in a temporary directory, writes untracked, ignored and
//! cache files into it, and removes it through `git_worktree_remove`. The over-cap case uses a sparse file, so no
//! gigabytes are written.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::Command;

use charliebot_core::test_support::LogCapture;
use charliebot_tasks::git::{
  git_worktree_dir_name, git_worktree_remove, git_worktree_remove_reporting,
};
use serde_json::Map;
use tempfile::TempDir;

const BRANCH: &str = "charliebot/task-archive";
const CAP_BYTES: u64 = 2 * 1024 * 1024 * 1024;

fn git(dir: &Path, args: &[&str]) {
  let output =
    Command::new("git").arg("-C").arg(dir).args(args).output().expect("git is installed");
  assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
}

struct Fixture {
  _tmp: TempDir,
  repo: PathBuf,
  worktrees: PathBuf,
  wt: PathBuf,
  run_dir: PathBuf,
}

/// A repository with one tracked commit, its `.gitignore`, and a task worktree on `BRANCH`. The run directory exists,
/// as it does for a real run.
fn fixture() -> Fixture {
  let tmp = tempfile::tempdir().expect("temporary directory is available");
  let repo = tmp.path().join("repo");
  let worktrees = tmp.path().join("worktrees");
  let run_dir = tmp.path().join("sessions/s1/data/runs/r1");
  fs::create_dir_all(&repo).unwrap();
  fs::create_dir_all(&worktrees).unwrap();
  fs::create_dir_all(&run_dir).unwrap();
  git(&repo, &["init", "-q", "-b", "main"]);
  git(&repo, &["config", "user.name", "Test"]);
  git(&repo, &["config", "user.email", "test@example.test"]);
  fs::write(repo.join(".gitignore"), ".venv/\n.uv-cache/\n.pixi-cache/\nbuild/\ntarget/\n")
    .unwrap();
  fs::write(repo.join("tracked.txt"), "tracked\n").unwrap();
  git(&repo, &["add", "."]);
  git(&repo, &["commit", "-q", "-m", "init"]);
  let wt = worktrees.join(git_worktree_dir_name(BRANCH));
  git(&repo, &["worktree", "add", "-q", "-b", BRANCH, &wt.display().to_string()]);
  Fixture { _tmp: tmp, repo, worktrees, wt, run_dir }
}

async fn remove(f: &Fixture) -> anyhow::Result<bool> {
  git_worktree_remove(
    &f.repo.display().to_string(),
    &f.wt,
    "thread-archive",
    &f.worktrees,
    &git_worktree_dir_name(BRANCH),
    &f.run_dir,
  )
  .await
}

fn write(path: &Path, content: &str) {
  fs::create_dir_all(path.parent().unwrap()).unwrap();
  fs::write(path, content).unwrap();
}

#[tokio::test]
#[ignore = "integration"]
async fn removal_archives_untracked_and_ignored_files_but_not_caches() {
  let f = fixture();
  write(&f.wt.join(".lane_round/judgment.md"), "judgment\n");
  write(&f.wt.join("scratch/notes.txt"), "notes\n");
  write(&f.wt.join("scratch/target"), "user file, not a cache directory\n");
  write(&f.wt.join("build/out.txt"), "build output\n");
  write(&f.wt.join(".venv/evidence-dir/result.txt"), "evidence\n");
  write(&f.wt.join(".venv/lib/python3/site.py"), "installed\n");
  write(&f.wt.join(".uv-cache/cache.bin"), "cache\n");
  write(&f.wt.join("target/debug/bin"), "binary\n");
  std::os::unix::fs::symlink("no-such-target", f.wt.join("scratch/dangling-link")).unwrap();

  let removed = remove(&f).await.expect("the removal succeeds");

  assert!(removed);
  assert!(!f.wt.exists(), "the worktree is removed");
  let archive = f.run_dir.join("worktree_archive");
  assert_eq!(fs::read_to_string(archive.join(".lane_round/judgment.md")).unwrap(), "judgment\n");
  assert_eq!(fs::read_to_string(archive.join("scratch/notes.txt")).unwrap(), "notes\n");
  assert_eq!(
    fs::read_to_string(archive.join("scratch/target")).unwrap(),
    "user file, not a cache directory\n"
  );
  assert_eq!(fs::read_to_string(archive.join("build/out.txt")).unwrap(), "build output\n");
  assert_eq!(
    fs::read_to_string(archive.join(".venv/evidence-dir/result.txt")).unwrap(),
    "evidence\n"
  );
  assert_eq!(
    fs::read_link(archive.join("scratch/dangling-link")).unwrap(),
    Path::new("no-such-target")
  );
  assert!(
    !archive.join(".venv/lib").exists(),
    "the installed environment is rebuilt, not archived"
  );
  assert!(!archive.join(".uv-cache").exists());
  assert!(!archive.join("target").exists());
}

#[tokio::test]
#[ignore = "integration"]
async fn removal_creates_no_archive_directory_when_nothing_qualifies() {
  let f = fixture();
  write(&f.wt.join(".uv-cache/cache.bin"), "cache\n");

  let removed = remove(&f).await.expect("the removal succeeds");

  assert!(removed);
  assert!(!f.run_dir.join("worktree_archive").exists());
}

#[tokio::test]
#[ignore = "integration"]
async fn archive_over_the_cap_keeps_the_worktree_and_warns() {
  let f = fixture();
  write(&f.wt.join("scratch/notes.txt"), "notes\n");
  write(&f.wt.join(".venv/evidence-dir/result.txt"), "evidence\n");
  let oversized = File::create(f.wt.join("scratch/oversized.bin")).unwrap();
  oversized.set_len(CAP_BYTES + 1).unwrap();
  let logs = LogCapture::default();
  let _capture = logs.install();

  let error = remove(&f).await.expect_err("an archive over the cap refuses the removal");

  let message = error.to_string();
  assert!(message.contains("over the 2147483648-byte limit"), "{message}");
  assert!(message.contains("the worktree is kept"), "{message}");
  assert!(f.wt.join("scratch/oversized.bin").exists());
  assert!(f.wt.join(".venv/evidence-dir/result.txt").exists(), "the pre-clean did not run");
  assert_eq!(fs::read_to_string(f.wt.join("scratch/notes.txt")).unwrap(), "notes\n");
  assert!(
    !f.run_dir.join("worktree_archive").exists(),
    "nothing is copied before the total is checked"
  );
  let text = logs.text();
  assert!(text.contains("worktree_archive_failed"), "{text}");
  assert!(text.contains("thread-archive"), "{text}");
}

#[tokio::test]
#[ignore = "integration"]
async fn archive_copy_failure_keeps_the_worktree_and_warns() {
  let f = fixture();
  write(&f.wt.join("scratch/notes.txt"), "notes\n");
  // A regular file where the archive directory must go makes the copy's directory creation fail.
  fs::write(f.run_dir.join("worktree_archive"), "not a directory\n").unwrap();
  let logs = LogCapture::default();
  let _capture = logs.install();

  let error = remove(&f).await.expect_err("a failed copy refuses the removal");

  let message = error.to_string();
  assert!(message.contains("the worktree is kept"), "{message}");
  assert_eq!(fs::read_to_string(f.wt.join("scratch/notes.txt")).unwrap(), "notes\n");
  let text = logs.text();
  assert!(text.contains("worktree_archive_failed"), "{text}");
  assert!(text.contains("thread-archive"), "{text}");
}

#[tokio::test]
#[ignore = "integration"]
async fn removal_writes_tracked_patch_for_staged_and_unstaged_changes() {
  let f = fixture();
  // A staged change to a tracked file, an unstaged change on top of it, and a staged new binary file: the patch
  // must give back all of them.
  write(&f.wt.join("tracked.txt"), "tracked\nstaged\n");
  git(&f.wt, &["add", "tracked.txt"]);
  write(&f.wt.join("tracked.txt"), "tracked\nstaged\nunstaged\n");
  fs::write(f.wt.join("bin.dat"), b"A\0B\0C").unwrap();
  git(&f.wt, &["add", "bin.dat"]);

  let removed = remove(&f).await.expect("the removal succeeds");

  assert!(removed);
  assert!(!f.wt.exists(), "the worktree is removed");
  let patch = f.run_dir.join("worktree_archive/tracked.patch");
  assert!(patch.is_file(), "tracked.patch is written");
  // Apply the patch on the same commit in a fresh checkout of the repository.
  let verify = f._tmp.path().join("verify");
  let commit = String::from_utf8(
    Command::new("git")
      .arg("-C")
      .arg(&f.repo)
      .args(["rev-parse", "HEAD"])
      .output()
      .expect("git is installed")
      .stdout,
  )
  .unwrap();
  git(&f.repo, &["clone", "-q", &f.repo.display().to_string(), &verify.display().to_string()]);
  git(&verify, &["checkout", "-q", commit.trim()]);
  git(&verify, &["apply", &patch.display().to_string()]);
  assert_eq!(
    fs::read_to_string(verify.join("tracked.txt")).unwrap(),
    "tracked\nstaged\nunstaged\n"
  );
  assert_eq!(fs::read(verify.join("bin.dat")).unwrap(), b"A\0B\0C");
}

#[tokio::test]
#[ignore = "integration"]
async fn removal_of_a_clean_tracked_tree_writes_no_tracked_patch() {
  let f = fixture();
  write(&f.wt.join("scratch/notes.txt"), "notes\n");

  let removed = remove(&f).await.expect("the removal succeeds");

  assert!(removed);
  let archive = f.run_dir.join("worktree_archive");
  assert!(archive.join("scratch/notes.txt").is_file());
  assert!(!archive.join("tracked.patch").exists(), "a clean tree writes no patch");
}

/// A bare origin holding one commit, cloned into the worktree at `rel`: every commit of the clone is on the remote
/// and its tree is clean, so the clone alone does not keep the removal.
fn clone_pushed(f: &Fixture, rel: &str) -> PathBuf {
  let tmp = f._tmp.path();
  let origin = tmp.join("nested-origin.git");
  let seed = tmp.join("nested-seed");
  fs::create_dir_all(&seed).unwrap();
  git(&seed, &["init", "-q", "-b", "main"]);
  git(&seed, &["config", "user.name", "Test"]);
  git(&seed, &["config", "user.email", "test@example.test"]);
  fs::write(seed.join("f.txt"), "f\n").unwrap();
  git(&seed, &["add", "."]);
  git(&seed, &["commit", "-qm", "init"]);
  git(&seed, &["init", "--bare", "-q", "-b", "main", &origin.display().to_string()]);
  git(&seed, &["push", "-q", &origin.display().to_string(), "main"]);
  let nested = f.wt.join(rel);
  git(&f.wt, &["clone", "-q", &origin.display().to_string(), &nested.display().to_string()]);
  git(&nested, &["config", "user.name", "Test"]);
  git(&nested, &["config", "user.email", "test@example.test"]);
  nested
}

#[tokio::test]
#[ignore = "integration"]
async fn removal_keeps_a_worktree_whose_nested_clone_has_an_unpushed_commit() {
  let f = fixture();
  let nested = clone_pushed(&f, "vendor/repo");
  write(&nested.join("f.txt"), "f\nlocal\n");
  git(&nested, &["commit", "-qam", "local"]);
  let logs = LogCapture::default();
  let _capture = logs.install();

  let error = remove(&f).await.expect_err("an unpushed nested commit refuses the removal");

  assert!(f.wt.exists(), "the worktree is kept");
  let message = error.to_string();
  assert!(message.contains("vendor/repo"), "{message}");
  let text = logs.text();
  assert!(text.contains("worktree_nested_repository_kept"), "{text}");
  assert!(text.contains("vendor/repo"), "{text}");
}

#[tokio::test]
#[ignore = "integration"]
async fn removal_keeps_a_worktree_whose_added_nested_clone_has_an_unpushed_commit() {
  let f = fixture();
  let nested = clone_pushed(&f, "vendor/repo");
  write(&nested.join("f.txt"), "f\nlocal\n");
  git(&nested, &["commit", "-qam", "local"]);
  // Once added, the clone is a gitlink of the outer index and no untracked listing names it.
  git(&f.wt, &["add", "vendor/repo"]);

  let error = remove(&f).await.expect_err("an unpushed nested commit refuses the removal");

  assert!(f.wt.exists(), "the worktree is kept");
  assert!(error.to_string().contains("vendor/repo"));
}

#[tokio::test]
#[ignore = "integration"]
async fn removal_keeps_a_worktree_whose_pushed_nested_clone_has_changes() {
  let f = fixture();
  let nested = clone_pushed(&f, "vendor/repo");
  write(&nested.join("notes.txt"), "notes\n");

  let error = remove(&f).await.expect_err("changes in a nested clone refuse the removal");

  assert!(f.wt.exists(), "the worktree is kept");
  assert!(error.to_string().contains("vendor/repo"));
}

#[tokio::test]
#[ignore = "integration"]
async fn removal_ignores_a_clean_pushed_nested_clone() {
  let f = fixture();
  clone_pushed(&f, "vendor/repo");

  let removed = remove(&f).await.expect("the removal succeeds");

  assert!(removed);
  assert!(!f.wt.exists(), "the worktree is removed");
}

#[tokio::test]
#[ignore = "integration"]
async fn removal_does_not_search_a_build_directory_for_nested_repositories() {
  let f = fixture();
  let nested = clone_pushed(&f, "target/inner");
  write(&nested.join("f.txt"), "f\nlocal\n");
  git(&nested, &["commit", "-qam", "local"]);

  let removed = remove(&f).await.expect("the removal succeeds");

  assert!(removed);
  assert!(!f.wt.exists(), "the worktree is removed");
}

#[tokio::test]
#[ignore = "integration"]
async fn two_cleanups_at_once_archive_and_remove_once() {
  let f = fixture();
  write(&f.wt.join("tracked.txt"), "changed\n");
  // Enough files that the second cleanup starts while the first one still works.
  for index in 0..500 {
    write(&f.wt.join(format!("scratch/{index}.txt")), "notes\n");
  }
  let repo = f.repo.display().to_string();
  let wt = f.wt.display().to_string();
  let fields = Map::new();
  let logs = LogCapture::default();
  let _capture = logs.install();
  let cleanup = || {
    git_worktree_remove_reporting(
      Some(&repo),
      Some(&wt),
      Some(BRANCH),
      "thread-archive",
      &f.worktrees,
      &f.run_dir,
      &fields,
      "Task worktree",
      "cleanup_failed",
      "remove_failed",
    )
  };

  let (first, second) = tokio::join!(cleanup(), cleanup());

  assert_eq!((first, second), (None, None));
  let text = logs.text();
  let archive = f.run_dir.join("worktree_archive");
  assert!(archive.join("tracked.patch").is_file());
  assert!(!archive.join("tracked.2.patch").exists(), "one archive");
  assert_eq!(text.matches("worktree_removed").count(), 1, "{text}");
  assert!(!text.contains("failed"), "{text}");
}

#[tokio::test]
#[ignore = "integration"]
async fn removal_of_a_partly_removed_worktree_keeps_the_earlier_patch() {
  let f = fixture();
  let archive = f.run_dir.join("worktree_archive");
  write(&archive.join("tracked.patch"), "earlier patch\n");
  fs::remove_file(f.wt.join("tracked.txt")).unwrap();

  assert!(remove(&f).await.expect("the removal succeeds"));

  assert_eq!(fs::read_to_string(archive.join("tracked.patch")).unwrap(), "earlier patch\n");
  let later = fs::read_to_string(archive.join("tracked.2.patch")).unwrap();
  assert!(later.contains("deleted file mode"), "{later}");
}
