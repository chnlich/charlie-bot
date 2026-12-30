//! The open pull requests and base commits that touch the files a review's diff changes, read when a review run starts
//! (`overlap_context`). Another task may already have opened or landed the same fix, and the review then reports its
//! task as superseded instead of landing it. The read is advisory: a failed read leaves a one-line note in the review
//! context and never stops the review.

use std::future::Future;
use std::path::Path;

use anyhow::Context as _;
use charliebot_core::git::REMOTE_NAME;
use serde::Deserialize;

use crate::git::{self, SUBPROCESS_GIT_READ_TIMEOUT_ASYNC};
use crate::github_api::{self, GhOutput};
use crate::review_text::{self, REVIEW_OVERLAP_RULE};

/// The most open pull requests the read asks `gh` for, newest first. An older one past this count is not read.
const OPEN_PULL_REQUEST_LIMIT: &str = "200";
/// The most entries the block lists. The entries past this count are named by one line that counts them.
const MAX_LISTED: usize = 10;
/// The most shared files the block names for one entry. The files past this count are counted in its line.
const MAX_SHARED_FILES: usize = 5;

/// One open pull request or base commit that touches a file of the review's diff.
#[derive(Debug, PartialEq, Eq)]
pub struct Overlap {
  /// `#6912` for a pull request, `commit 0b94af92b7` for a base commit.
  pub reference: String,
  pub title: String,
  /// The diff's files that this entry touches.
  pub shared_files: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PullRequest {
  number: u64,
  title: String,
  head_ref_name: String,
  files: Vec<ChangedFile>,
}

#[derive(Deserialize)]
struct ChangedFile {
  path: String,
}

/// The overlap block of the review context: the rule and the listed overlaps, or the one-line note when the read
/// failed. None when nothing overlaps, so the review context leaves the block out.
pub async fn overlap_context(worktree: &Path, branch: &str, base: &str) -> Option<String> {
  let run = move |args: Vec<String>| async move { github_api::run_gh(worktree, &args).await };
  overlap_context_with(&run, worktree, branch, base).await
}

/// `overlap_context` over a `gh` runner, so a test can give the read its reply.
async fn overlap_context_with<Run, Fut>(
  run: &Run,
  worktree: &Path,
  branch: &str,
  base: &str,
) -> Option<String>
where
  Run: Fn(Vec<String>) -> Fut,
  Fut: Future<Output = anyhow::Result<GhOutput>>,
{
  match read_overlaps(run, worktree, branch, base).await {
    Ok(overlaps) => overlap_block(&overlaps),
    Err(error) => {
      let reason = format!("{error:#}").split_whitespace().collect::<Vec<_>>().join(" ");
      tracing::warn!(target: "charliebot_tasks", worktree = %worktree.display(), reason = %reason, "review_overlap_unread");
      Some(format!("**Overlapping changes:** not read: {reason}"))
    }
  }
}

/// The open pull requests and the base commits that touch a file the task branch changes against its base. The base is
/// fetched first, so its commits are current. A diff that names no file reads no pull requests.
async fn read_overlaps<Run, Fut>(
  run: &Run,
  worktree: &Path,
  branch: &str,
  base: &str,
) -> anyhow::Result<Vec<Overlap>>
where
  Run: Fn(Vec<String>) -> Fut,
  Fut: Future<Output = anyhow::Result<GhOutput>>,
{
  let published = review_text::review_published_branch(base);
  let landing = review_text::review_landing_target(base);
  fetch_published(worktree, published).await?;
  let files = git::changed_paths(worktree, &format!("{landing}...{branch}")).await?;
  if files.is_empty() {
    return Ok(Vec::new());
  }
  let mut overlaps = pull_request_overlaps(run, branch, &files).await?;
  overlaps.extend(commit_overlaps(worktree, &landing, branch, &files).await?);
  Ok(overlaps)
}

/// `git fetch <remote> <published>` in `worktree`, retried while it fails on a passing fetch cause: a `git worktree
/// add` of the same clone holds a half-written HEAD that the fetch's connectivity check reads.
async fn fetch_published(worktree: &Path, published: &str) -> anyhow::Result<()> {
  let args = ["fetch", REMOTE_NAME, published];
  let (ok, _, stderr) = crate::fetch_retry::retry_fetch(
    crate::fetch_retry::FETCH_RETRY_PAUSE,
    crate::fetch_retry::is_passing_fetch_failure,
    || git::git_stdout(worktree, &args, SUBPROCESS_GIT_READ_TIMEOUT_ASYNC, "git fetch"),
  )
  .await;
  anyhow::ensure!(ok, "git fetch failed in {}: {stderr}", worktree.display());
  Ok(())
}

/// Runs one read-class git command in `worktree` and returns its stdout.
async fn git_read(worktree: &Path, args: &[&str], label: &str) -> anyhow::Result<String> {
  let (ok, stdout, stderr) =
    git::git_stdout(worktree, args, SUBPROCESS_GIT_READ_TIMEOUT_ASYNC, label).await;
  anyhow::ensure!(ok, "{label} failed in {}: {stderr}", worktree.display());
  Ok(stdout)
}

/// The open pull requests whose head branch is not the task's own and whose files include a file of the diff, in the
/// order `gh` lists them.
async fn pull_request_overlaps<Run, Fut>(
  run: &Run,
  branch: &str,
  files: &[String],
) -> anyhow::Result<Vec<Overlap>>
where
  Run: Fn(Vec<String>) -> Fut,
  Fut: Future<Output = anyhow::Result<GhOutput>>,
{
  let args: Vec<String> = [
    "pr",
    "list",
    "--state",
    "open",
    "--limit",
    OPEN_PULL_REQUEST_LIMIT,
    "--json",
    "number,title,headRefName,files",
  ]
  .into_iter()
  .map(String::from)
  .collect();
  let output = run(args).await?;
  anyhow::ensure!(output.success, "gh pr list failed: {}", output.stderr.trim());
  let pulls: Vec<PullRequest> = serde_json::from_slice(&output.stdout)
    .context("gh pr list printed JSON that does not parse")?;
  Ok(
    pulls
      .into_iter()
      .filter(|pull| pull.head_ref_name != branch)
      .filter_map(|pull| {
        let shared_files: Vec<String> = pull
          .files
          .into_iter()
          .map(|file| file.path)
          .filter(|path| files.contains(path))
          .collect();
        (!shared_files.is_empty()).then(|| Overlap {
          reference: format!("#{}", pull.number),
          title: pull.title,
          shared_files,
        })
      })
      .collect(),
  )
}

/// The base commits after the branch point that touch a file of the diff, newest first. The three-dot range's left side
/// is the base's commits after the branch point, and the pathspec limits each commit's file list to the diff's files.
async fn commit_overlaps(
  worktree: &Path,
  landing: &str,
  branch: &str,
  files: &[String],
) -> anyhow::Result<Vec<Overlap>> {
  let range = format!("{landing}...{branch}");
  let mut args = vec![
    "log",
    "--left-only",
    "--abbrev=10",
    "--format=%h%x09%s",
    "--name-only",
    range.as_str(),
    "--",
  ];
  args.extend(files.iter().map(String::as_str));
  let log = git_read(worktree, &args, "git log").await?;
  Ok(parse_commit_log(&log))
}

/// The commits in `git log --format=%h%x09%s --name-only` output: each commit's `<short sha>\t<subject>` line, then the
/// files it touches. A merge commit names no file, so it shares none of the diff's files and is left out.
fn parse_commit_log(log: &str) -> Vec<Overlap> {
  let mut commits: Vec<Overlap> = Vec::new();
  for line in log.lines() {
    if let Some((sha, subject)) = line.split_once('\t') {
      commits.push(Overlap {
        reference: format!("commit {sha}"),
        title: subject.to_string(),
        shared_files: Vec::new(),
      });
    } else if !line.is_empty() {
      commits
        .last_mut()
        .expect("git log prints a commit line before its files")
        .shared_files
        .push(line.to_string());
    }
  }
  commits.retain(|commit| !commit.shared_files.is_empty());
  commits
}

/// The block for the review context: the header that states the rule, one line per listed overlap, and one line that
/// counts the overlaps past `MAX_LISTED`. None when there is no overlap.
fn overlap_block(overlaps: &[Overlap]) -> Option<String> {
  if overlaps.is_empty() {
    return None;
  }
  let mut lines = vec![format!(
    "**Overlapping changes:** open pull requests and base commits that touch this diff's files. {REVIEW_OVERLAP_RULE}"
  )];
  for overlap in overlaps.iter().take(MAX_LISTED) {
    let mut files: Vec<String> =
      overlap.shared_files.iter().take(MAX_SHARED_FILES).map(|path| format!("`{path}`")).collect();
    if overlap.shared_files.len() > MAX_SHARED_FILES {
      files.push(format!("{} more", overlap.shared_files.len() - MAX_SHARED_FILES));
    }
    lines.push(format!("- {} {} (shared: {})", overlap.reference, overlap.title, files.join(", ")));
  }
  if overlaps.len() > MAX_LISTED {
    lines.push(format!("- {} more not listed", overlaps.len() - MAX_LISTED));
  }
  Some(lines.join("\n"))
}

#[cfg(test)]
mod tests {
  use std::path::{Path, PathBuf};
  use std::process::Command;

  use super::*;
  use crate::delivery_mode::Delivery;
  use crate::prompts;

  fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
      .arg("-C")
      .arg(dir)
      .args([
        "-c",
        "user.name=Synthetic",
        "-c",
        "user.email=synthetic@example.test",
        "-c",
        "commit.gpgsign=false",
      ])
      .args(args)
      .env("GIT_CONFIG_GLOBAL", "/dev/null")
      .env("GIT_CONFIG_NOSYSTEM", "1")
      .output()
      .expect("git runs");
    assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8(output.stdout).expect("git prints UTF-8").trim().to_string()
  }

  fn commit(dir: &Path, file: &str, message: &str) {
    std::fs::write(dir.join(file), format!("{message}\n")).expect("the file is written");
    git(dir, &["add", file]);
    git(dir, &["commit", "-q", "-m", message]);
  }

  /// A repository whose origin is a bare repository. The task branch is cut after `main`'s first commit, which changes
  /// `a.rs`. Then `main` gains two commits, one on `a.rs` and one on `z.rs`, and the task branch changes `task_file`.
  fn repo_with_task(root: &Path, task_file: &str) -> PathBuf {
    let origin = root.join("origin.git");
    std::fs::create_dir(&origin).expect("the origin directory is created");
    git(&origin, &["init", "-q", "--bare", "--initial-branch=main"]);
    let repo = root.join("repo");
    std::fs::create_dir(&repo).expect("the repository directory is created");
    git(&repo, &["init", "-q", "-b", "main"]);
    commit(&repo, "a.rs", "older a");
    git(&repo, &["remote", "add", "origin", origin.to_str().expect("the path is UTF-8")]);
    git(&repo, &["push", "-q", "origin", "main"]);
    git(&repo, &["branch", "task"]);
    commit(&repo, "a.rs", "base fixes a");
    commit(&repo, "z.rs", "base touches z");
    git(&repo, &["push", "-q", "origin", "main"]);
    git(&repo, &["checkout", "-q", "task"]);
    commit(&repo, task_file, "task change");
    repo
  }

  /// A `gh` reply with a successful status and `stdout` as its body.
  fn gh_reply(stdout: &str) -> anyhow::Result<GhOutput> {
    Ok(GhOutput { success: true, stdout: stdout.as_bytes().to_vec(), stderr: String::new() })
  }

  /// The review prompt for a task whose overlap block is `overlap`.
  fn review_prompt(overlap: Option<&str>) -> String {
    let lines = review_text::review_context_lines("the spec", "", None, overlap, "the hint");
    prompts::review_task_context(
      "task",
      "/wt",
      "origin/main",
      review_text::ReviewCommits { work_commits: 1, fix_rounds_left: 2 },
      Delivery::Land,
      Path::new("/log/events.jsonl"),
      &lines.join("\n"),
    )
  }

  #[ignore = "integration"]
  #[tokio::test]
  async fn an_open_pull_request_and_a_base_commit_that_touch_the_diff_are_listed_in_the_review_prompt()
   {
    let root = tempfile::tempdir().expect("a temporary directory");
    let repo = repo_with_task(root.path(), "a.rs");
    let pulls = r#"[
      {"number":7,"title":"fix(a): the same fix","headRefName":"charliebot/task-other","files":[{"path":"a.rs"},{"path":"b.rs"}]},
      {"number":8,"title":"fix(z): unrelated","headRefName":"charliebot/task-unrelated","files":[{"path":"z.rs"}]},
      {"number":9,"title":"fix(a): this task's own branch","headRefName":"task","files":[{"path":"a.rs"}]}
    ]"#;
    let run = |_args: Vec<String>| std::future::ready(gh_reply(pulls));
    let overlaps =
      read_overlaps(&run, &repo, "task", "origin/main").await.expect("the reads succeed");
    assert_eq!(
      overlaps.len(),
      2,
      "pull #8 (other file), #9 (own branch) and base z.rs are left out: {overlaps:?}"
    );
    assert_eq!(overlaps[0].reference, "#7");
    assert_eq!(overlaps[0].shared_files, ["a.rs"]);
    assert!(overlaps[1].reference.starts_with("commit "), "{overlaps:?}");
    assert_eq!(overlaps[1].title, "base fixes a");
    assert_eq!(overlaps[1].shared_files, ["a.rs"]);

    let block = overlap_context_with(&run, &repo, "task", "origin/main")
      .await
      .expect("the overlaps make a block");
    assert!(review_prompt(Some(&block)).contains(&block), "the block reaches the review prompt");
  }

  #[ignore = "integration"]
  #[tokio::test]
  async fn a_diff_that_no_open_pull_request_or_base_commit_touches_leaves_the_block_out() {
    let root = tempfile::tempdir().expect("a temporary directory");
    let repo = repo_with_task(root.path(), "task.rs");
    let pulls = r#"[{"number":8,"title":"fix(z): unrelated","headRefName":"charliebot/task-unrelated","files":[{"path":"z.rs"}]}]"#;
    let run = |_args: Vec<String>| std::future::ready(gh_reply(pulls));
    let overlap = overlap_context_with(&run, &repo, "task", "origin/main").await;
    assert_eq!(overlap, None);
    let lines =
      review_text::review_context_lines("the spec", "", None, overlap.as_deref(), "the hint");
    assert_eq!(lines.len(), 2, "only the spec and the hint are context lines: {lines:?}");
  }

  #[ignore = "integration"]
  #[tokio::test]
  async fn a_failing_github_read_leaves_a_one_line_note_and_the_review_prompt_still_builds() {
    let root = tempfile::tempdir().expect("a temporary directory");
    let repo = repo_with_task(root.path(), "a.rs");
    let run = |_args: Vec<String>| {
      std::future::ready(Ok(GhOutput {
        success: false,
        stdout: Vec::new(),
        stderr: "gh: HTTP 502\nBad Gateway\n".to_string(),
      }))
    };
    let note = overlap_context_with(&run, &repo, "task", "origin/main")
      .await
      .expect("a failed read leaves a note instead of no block");
    assert!(!note.contains('\n'), "the note is one line: {note}");
    assert!(note.contains("HTTP 502 Bad Gateway"), "the note carries gh's reason: {note}");
    let prompt = review_prompt(Some(&note));
    assert!(prompt.contains(&note), "the note reaches the review prompt: {prompt}");
    assert!(
      prompt.contains("the spec") && prompt.contains("the hint"),
      "the review prompt still builds: {prompt}"
    );
  }

  #[test]
  fn the_block_lists_at_most_ten_entries_and_five_files_each_and_counts_the_rest() {
    let overlaps: Vec<Overlap> = (1..=12)
      .map(|number| Overlap {
        reference: format!("#{number}"),
        title: format!("fix {number}"),
        shared_files: (0..7).map(|index| format!("f{index}.rs")).collect(),
      })
      .collect();
    let block = overlap_block(&overlaps).expect("overlaps make a block");
    let entries: Vec<&str> = block.lines().filter(|line| line.starts_with("- ")).collect();
    assert_eq!(entries.len(), MAX_LISTED + 1, "{block}");
    assert_eq!(entries[0].matches('`').count(), 2 * MAX_SHARED_FILES, "{block}");
    assert!(entries[0].contains(&(7 - MAX_SHARED_FILES).to_string()), "{block}");
    assert!(entries[MAX_LISTED].contains(&(12 - MAX_LISTED).to_string()), "{block}");
  }
}
