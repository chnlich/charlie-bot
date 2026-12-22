//! Squash a branch into one commit on its base.
//!
//! A branch of several commits lands as one commit. Its parent is the base tip, its tree is the branch merged onto that
//! base (the tree `git merge --squash` gives), and its message is the landing's title, its body, the subjects of the
//! commits it replaces (oldest first), and each `View:` trailer those commits carry, once. A branch of one commit keeps
//! its history.
//!
//! The tree is never the branch's own tree. A branch that started from an older base would take the base's files back
//! to the versions it started from, reverting each change the base made to a file the branch never touched. The merge
//! keeps those changes. A conflict in the merge refuses the landing, naming each conflicting file.
//!
//! A branch that holds a merge keeps its history while the base has not moved past it. A rebase would replay its merges,
//! so the head is not rebased then. The merge commits name no subject of their own, so the message lists the work commits.
//!
//! The CI gate tests the squash commit, so the commit that passed CI is the commit that reaches the base.
//!
//! Each call reads its base once and uses that sha for every step, so the parent and the tree of one commit name the
//! same base. `squash_landing` reads main for a session's call. `squash_queued` takes the base that its queued round
//! pinned, so the write names the same base as its lease.

use std::path::Path;

use charliebot_core::git::remote_ref;
use serde_json::Value;

use super::history;
use super::shared::{
  CommitMessage, GIT_WRITE_TIMEOUT, LandOptions, LandRemote, ResolvedPrText, TaskLanding,
  commits_ahead, gh_json, resolve_pr_text,
};
use crate::git;
use crate::web_screenshots;
use crate::web_screenshots::ViewLine;

/// The squash the head takes onto its base: the work commits it replaces, and the tree of its one commit.
struct Squash {
  /// The work commits ahead of the base, newest first.
  commits: Vec<CommitMessage>,
  /// The head merged onto the base: the tree the squash commit takes.
  merged_tree: String,
}

/// The squash the head takes onto `base`, or `None` when it keeps its history: a branch of one commit, or a branch with a
/// merge that already holds the base's tip.
async fn squash_of(worktree: &Path, base: &str) -> anyhow::Result<Option<Squash>> {
  let commits = commits_ahead(worktree, base).await?;
  if history::has_merge(worktree, base).await? {
    if history::holds_base_tip(worktree, base).await? {
      return Ok(None);
    }
  } else if commits.len() <= 1 {
    return Ok(None);
  }
  let merged_tree = merged_tree(worktree, base).await?;
  Ok(Some(Squash { commits, merged_tree }))
}

/// Squashes the branch's commits past `published` into one commit under the title and body of `options`. A branch of one
/// commit, or a branch with a merge that holds the base's tip, keeps its history. A branch of several commits needs both
/// values. The base is read once, at this call.
pub(crate) async fn squash_landing(
  ctx: &TaskLanding,
  published: &str,
  options: &LandOptions,
) -> anyhow::Result<()> {
  let base = pinned_base(&ctx.worktree, published).await?;
  let Some(squash) = squash_of(&ctx.worktree, &base).await? else {
    return Ok(());
  };
  let text = resolve_pr_text(&squash.commits, options)?;
  write_squash(&ctx.worktree, &base, &squash, &text).await
}

/// Squashes a queued head that still needs a squash onto `base`, the main tip its round pinned, under the title and body
/// of its draft PR. A head with no draft PR takes the title of its one work commit; a head of several commits is refused
/// by name: the session must land it again with `--title` and `--body` or `--body-file`.
pub(crate) async fn squash_queued<R: LandRemote>(
  ctx: &TaskLanding,
  base: &str,
  pr_url: Option<&str>,
  remote: &R,
) -> anyhow::Result<()> {
  let Some(squash) = squash_of(&ctx.worktree, base).await? else {
    return Ok(());
  };
  let text = match pr_url {
    Some(pr_url) => remote.pr_text(ctx, pr_url).await?,
    None if squash.commits.len() <= 1 => resolve_pr_text(&squash.commits, &LandOptions::default())?,
    None => anyhow::bail!(
      "task session {} has a queued head of {} commits ahead of {base} and no draft PR that names its squash \
       text; `charliebot land` must run again with --title and --body or --body-file",
      ctx.session_id,
      squash.commits.len()
    ),
  };
  write_squash(&ctx.worktree, base, &squash, &text).await
}

/// The title and body of a draft PR, as GitHub holds them. An empty body may read as null, which is an empty body here.
pub(crate) async fn read_pr_text(worktree: &Path, pr_url: &str) -> anyhow::Result<ResolvedPrText> {
  let pr = gh_json(worktree, &["pr", "view", pr_url, "--json", "title,body"]).await?;
  let title = match &pr["title"] {
    Value::String(title) if !title.trim().is_empty() => title.clone(),
    _ => anyhow::bail!("gh printed no title for {pr_url}"),
  };
  let body = match &pr["body"] {
    Value::String(body) => body.clone(),
    Value::Null => String::new(),
    _ => anyhow::bail!("gh printed a body that is neither text nor null for {pr_url}"),
  };
  Ok(ResolvedPrText { title, body })
}

/// The main tip a squash lands on: `published`'s remote-tracking ref at this call.
pub(crate) async fn pinned_base(worktree: &Path, published: &str) -> anyhow::Result<String> {
  let base_ref = remote_ref(published);
  git::git_rev_parse(worktree, &base_ref)
    .await
    .ok_or_else(|| anyhow::anyhow!("{base_ref} does not resolve in {}", worktree.display()))
}

/// The tree `git merge --squash` gives for the head merged onto `base`, computed without touching the worktree. A
/// conflict refuses the landing and names each conflicting file.
async fn merged_tree(worktree: &Path, base: &str) -> anyhow::Result<String> {
  let (tree, files) = merge_head(worktree, base).await?;
  if files.is_empty() {
    return Ok(tree);
  }
  anyhow::bail!(
    "merging the branch into {base} conflicts in {}; merge the base into the task branch, resolve the conflicts \
     there, and run charliebot land again",
    files.join(", ")
  )
}

/// Whether the head merged onto `base` has the tree of `written`, a commit that a squash wrote onto `base`. A head that
/// conflicts with `base` has no such tree.
pub(crate) async fn merges_to_tree_of(
  worktree: &Path,
  base: &str,
  written: &str,
) -> anyhow::Result<bool> {
  let (tree, files) = merge_head(worktree, base).await?;
  if !files.is_empty() {
    return Ok(false);
  }
  let Some(written_tree) =
    git::git_rev_parse_optional(worktree, &format!("{written}^{{tree}}")).await
  else {
    anyhow::bail!("{written} holds no tree in {}", worktree.display());
  };
  Ok(tree == written_tree)
}

/// The tree that `git merge-tree` gives for the head merged onto `base`, and the files that conflict in that merge
/// (none when it is clean), computed without touching the worktree.
async fn merge_head(worktree: &Path, base: &str) -> anyhow::Result<(String, Vec<String>)> {
  let (ok, out, err) = git::git_stdout(
    worktree,
    &["merge-tree", "--write-tree", "--name-only", "--no-messages", base, "HEAD"],
    GIT_WRITE_TIMEOUT,
    "git merge-tree",
  )
  .await;
  let mut lines = out.lines();
  let tree = lines.next().unwrap_or_default().trim().to_string();
  if tree.len() != 40 || !tree.bytes().all(|byte| byte.is_ascii_hexdigit()) {
    anyhow::bail!("merging the branch into {base} failed in {}: {err}", worktree.display());
  }
  if ok {
    return Ok((tree, Vec::new()));
  }
  // A conflicting merge exits 1 and lists each conflicting file after the tree, one per line.
  let files: Vec<String> =
    lines.map(|file| file.trim_end().to_string()).filter(|file| !file.is_empty()).collect();
  if files.is_empty() {
    anyhow::bail!("merging the branch into {base} failed in {}: {err}", worktree.display());
  }
  Ok((tree, files))
}

/// Writes the squash commit of `squash` on `base` under `text` and moves the head to it. The worktree and its index move
/// to the commit's tree, so the session's checkout matches the commit the landing pushes.
async fn write_squash(
  worktree: &Path,
  base: &str,
  squash: &Squash,
  text: &ResolvedPrText,
) -> anyhow::Result<()> {
  let commits = &squash.commits;
  let mut paragraphs = vec![text.title.trim().to_string()];
  let body = text.body.trim();
  if !body.is_empty() {
    paragraphs.push(body.to_string());
  }
  // `commits` lists the newest commit first; the message lists the squashed subjects oldest first. A single commit's
  // subject is the title the squash takes, so the list starts at two commits.
  if commits.len() > 1 {
    let subjects: Vec<String> =
      commits.iter().rev().map(|commit| format!("- {}", commit.subject)).collect();
    paragraphs.push(subjects.join("\n"));
  }
  let views = view_trailers(commits, text);
  if !views.is_empty() {
    let lines: Vec<String> = views.iter().map(ToString::to_string).collect();
    paragraphs.push(lines.join("\n"));
  }
  // Each `-m` is one paragraph of the message, so no message file is written.
  let mut args = vec!["commit-tree", squash.merged_tree.as_str(), "-p", base];
  for paragraph in &paragraphs {
    args.extend(["-m", paragraph.as_str()]);
  }
  let (ok, sha, err) = git::git_stdout(worktree, &args, GIT_WRITE_TIMEOUT, "git commit-tree").await;
  if !ok {
    anyhow::bail!("writing the squash commit failed in {}: {err}", worktree.display());
  }
  // A two-tree read from the old head to the squash commit moves the index and the files that differ, and refuses a
  // local change that the move would overwrite.
  let (ok, _, err) = git::git_stdout(
    worktree,
    &["read-tree", "-m", "-u", "HEAD", &sha],
    GIT_WRITE_TIMEOUT,
    "git read-tree",
  )
  .await;
  if !ok {
    anyhow::bail!(
      "moving the worktree to the squash commit {sha} failed in {}: {err}",
      worktree.display()
    );
  }
  // The head moves as a commit of the branch, so its reflog reads `commit (squash)`. A reset would read as the run
  // dropping its commits (see `work_branch::own_commits`).
  let (ok, _, err) = git::git_stdout(
    worktree,
    &["update-ref", "-m", "commit (squash): landing", "HEAD", &sha],
    GIT_WRITE_TIMEOUT,
    "git update-ref",
  )
  .await;
  if !ok {
    anyhow::bail!(
      "moving the head to the squash commit {sha} failed in {}: {err}",
      worktree.display()
    );
  }
  Ok(())
}

/// The `View:` values the squashed commits carry, each once, leaving out a value the title or body already carries.
fn view_trailers(commits: &[CommitMessage], text: &ResolvedPrText) -> Vec<ViewLine> {
  let carried = web_screenshots::view_lines_of_message(&format!("{}\n{}", text.title, text.body));
  let mut views: Vec<ViewLine> = Vec::new();
  let oldest_first = commits.iter().rev();
  for commit in oldest_first {
    for view in web_screenshots::view_lines_of_message(&commit.body) {
      if !carried.contains(&view) && !views.contains(&view) {
        views.push(view);
      }
    }
  }
  views
}
