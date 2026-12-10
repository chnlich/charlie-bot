//! Squash a branch into one commit on its base.
//!
//! A linear branch of several commits lands as one commit. The commit's tree is the branch head's tree, its parent is
//! the base tip, and its message is the landing's title, its body, the subjects of the commits it replaces (oldest
//! first), and each `View:` trailer those commits carry, once. A branch of one commit keeps its history.
//!
//! A branch that holds a merge keeps its history while the base has not moved. Once the base has moved, the branch
//! lands as one commit the same way, but its tree is the head merged into the base, the tree `git merge --squash`
//! gives. The head is not rebased then, since a rebase would replay the merges. A conflict in that merge refuses the
//! landing, naming each conflicting file. The merge commits name no subject of their own, so the message lists the
//! work commits.
//!
//! The CI gate tests the squash commit, so the commit that passed CI is the commit that reaches the base.
//!
//! `squash_landing` runs in the `land` call after its rebase step, with the title and body the call gives.
//! `squash_queued` runs in a queued landing after its rebase step: a head that still needs a squash takes the title and
//! body of its draft PR. A head with no draft PR takes the title of its one work commit; a head of several commits has
//! no text to squash under, so it is refused.

use std::path::Path;

use charliebot_core::git::remote_ref;
use serde_json::Value;

use super::history;
use super::shared::{
  CommitMessage, GIT_READ_TIMEOUT, GIT_WRITE_TIMEOUT, LandOptions, LandRemote, ResolvedPrText, TaskLanding,
  commits_ahead, gh_json, resolve_pr_text,
};
use crate::git;
use crate::web_screenshots;

/// The squash the head takes: the work commits it replaces, and the merged tree its one commit takes when the base has
/// moved past a merge.
struct Squash {
  /// The work commits ahead of the base, newest first.
  commits: Vec<CommitMessage>,
  /// The head merged into the base. `None` when the squash takes the head's own tree.
  merged_tree: Option<String>,
}

/// The squash the head takes, or `None` when it keeps its history: a branch of one commit, or a branch with a merge
/// whose base has not moved.
async fn squash_of(worktree: &Path, published: &str) -> anyhow::Result<Option<Squash>> {
  let base_ref = remote_ref(published);
  let commits = commits_ahead(worktree, published).await?;
  if history::has_merge(worktree, &base_ref).await? {
    if history::holds_base_tip(worktree, &base_ref).await? {
      return Ok(None);
    }
    let merged_tree = merged_tree(worktree, &base_ref).await?;
    return Ok(Some(Squash { commits, merged_tree: Some(merged_tree) }));
  }
  if commits.len() <= 1 {
    return Ok(None);
  }
  Ok(Some(Squash { commits, merged_tree: None }))
}

/// Squashes the branch's commits past `published` into one commit under the title and body of `options`. A branch of
/// one commit, or a branch with a merge whose base has not moved, keeps its history. A branch of several commits needs
/// both values.
pub(crate) async fn squash_landing(ctx: &TaskLanding, published: &str, options: &LandOptions) -> anyhow::Result<()> {
  let Some(squash) = squash_of(&ctx.worktree, published).await? else {
    return Ok(());
  };
  let text = resolve_pr_text(&squash.commits, options)?;
  write_squash(&ctx.worktree, published, &squash, &text).await
}

/// Squashes a queued head that still needs a squash under the title and body of its draft PR. A head with no draft PR
/// takes the title of its one work commit; a head of several commits is refused by name: the session must land it
/// again with `--title` and `--body` or `--body-file`.
pub(crate) async fn squash_queued<R: LandRemote>(
  ctx: &TaskLanding,
  published: &str,
  pr_url: Option<&str>,
  remote: &R,
) -> anyhow::Result<()> {
  let Some(squash) = squash_of(&ctx.worktree, published).await? else {
    return Ok(());
  };
  let text = match pr_url {
    Some(pr_url) => remote.pr_text(ctx, pr_url).await?,
    None if squash.commits.len() <= 1 => resolve_pr_text(&squash.commits, &LandOptions::default())?,
    None => anyhow::bail!(
      "task session {} has a queued head of {} commits ahead of {published} and no draft PR that names its squash \
       text; `charliebot land` must run again with --title and --body or --body-file",
      ctx.session_id,
      squash.commits.len()
    ),
  };
  write_squash(&ctx.worktree, published, &squash, &text).await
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

/// The tree `git merge --squash` gives for the head merged into `base_ref`, computed without touching the worktree. A
/// conflict refuses the landing and names each conflicting file.
async fn merged_tree(worktree: &Path, base_ref: &str) -> anyhow::Result<String> {
  let (ok, out, err) = git::git_stdout(
    worktree,
    &["merge-tree", "--write-tree", "--name-only", "--no-messages", base_ref, "HEAD"],
    GIT_WRITE_TIMEOUT,
    "git merge-tree",
  )
  .await;
  let mut lines = out.lines();
  let tree = lines.next().unwrap_or_default().trim().to_string();
  if tree.len() != 40 || !tree.bytes().all(|byte| byte.is_ascii_hexdigit()) {
    anyhow::bail!("merging the branch into {base_ref} failed in {}: {err}", worktree.display());
  }
  if ok {
    return Ok(tree);
  }
  // A conflicting merge exits 1 and lists each conflicting file after the tree, one per line.
  let files: Vec<&str> = lines.map(str::trim_end).filter(|file| !file.is_empty()).collect();
  if files.is_empty() {
    anyhow::bail!("merging the branch into {base_ref} failed in {}: {err}", worktree.display());
  }
  anyhow::bail!(
    "the branch holds a merge and {base_ref} has moved, and merging the branch into {base_ref} conflicts in {}; \
     merge {base_ref} into the task branch, resolve the conflicts there, and run charliebot land again",
    files.join(", ")
  )
}

/// Writes the squash commit of `squash` under `text` and moves the head to it. The tree is the merged tree when the
/// squash has one, else the head's tree. A merged tree also moves the worktree and its index to that tree, so the
/// session's checkout matches the commit the landing pushes.
async fn write_squash(worktree: &Path, published: &str, squash: &Squash, text: &ResolvedPrText) -> anyhow::Result<()> {
  let base_ref = remote_ref(published);
  let commits = &squash.commits;
  let mut paragraphs = vec![text.title.trim().to_string()];
  let body = text.body.trim();
  if !body.is_empty() {
    paragraphs.push(body.to_string());
  }
  // `commits` lists the newest commit first; the message lists the squashed subjects oldest first. A single commit's
  // subject is the title the squash takes, so the list starts at two commits.
  if commits.len() > 1 {
    let subjects: Vec<String> = commits.iter().rev().map(|commit| format!("- {}", commit.subject)).collect();
    paragraphs.push(subjects.join("\n"));
  }
  let views = view_trailers(commits, text);
  if !views.is_empty() {
    let lines: Vec<String> = views.iter().map(ToString::to_string).collect();
    paragraphs.push(lines.join("\n"));
  }
  let tree = match &squash.merged_tree {
    Some(tree) => tree.clone(),
    None => {
      let (ok, tree, err) =
        git::git_stdout(worktree, &["rev-parse", "HEAD^{tree}"], GIT_READ_TIMEOUT, "git rev-parse").await;
      if !ok {
        anyhow::bail!("reading the head tree failed in {}: {err}", worktree.display());
      }
      tree
    }
  };
  // Each `-m` is one paragraph of the message, so no message file is written.
  let mut args = vec!["commit-tree", tree.as_str(), "-p", base_ref.as_str()];
  for paragraph in &paragraphs {
    args.extend(["-m", paragraph.as_str()]);
  }
  let (ok, sha, err) = git::git_stdout(worktree, &args, GIT_WRITE_TIMEOUT, "git commit-tree").await;
  if !ok {
    anyhow::bail!("writing the squash commit failed in {}: {err}", worktree.display());
  }
  if squash.merged_tree.is_some() {
    // A two-tree read from the old head to the squash commit moves the index and the files that differ, and refuses a
    // local change that the move would overwrite.
    let (ok, _, err) =
      git::git_stdout(worktree, &["read-tree", "-m", "-u", "HEAD", &sha], GIT_WRITE_TIMEOUT, "git read-tree").await;
    if !ok {
      anyhow::bail!("moving the worktree to the squash commit {sha} failed in {}: {err}", worktree.display());
    }
  }
  let (ok, _, err) = git::git_stdout(worktree, &["reset", "-q", "--soft", &sha], GIT_WRITE_TIMEOUT, "git reset").await;
  if !ok {
    anyhow::bail!("moving the head to the squash commit {sha} failed in {}: {err}", worktree.display());
  }
  Ok(())
}

/// The `View:` values the squashed commits carry, each once, leaving out a value the title or body already carries.
fn view_trailers(commits: &[CommitMessage], text: &ResolvedPrText) -> Vec<web_screenshots::ViewLine> {
  let carried = web_screenshots::view_lines_of_message(&format!("{}\n{}", text.title, text.body));
  let mut views: Vec<web_screenshots::ViewLine> = Vec::new();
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
