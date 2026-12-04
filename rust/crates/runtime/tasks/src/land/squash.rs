//! Squash linear branch histories while preserving histories that contain merges.
//!
//! A linear branch of several commits lands as one commit. The commit's tree is the branch head's
//! tree, its parent is the base tip, and its message is the landing's title, its body, the subjects of the commits it
//! replaces (oldest first), and each `View:` trailer those commits carry, once. The CI gate tests that commit, so the
//! commit that passed CI is the commit that reaches the base. A branch of one commit or with a merge keeps its history.
//!
//! `squash_landing` runs in the `land` call after its rebase, with the title and body the call gives. `squash_queued`
//! runs in a queued landing after its rebase: a linear head that still holds several commits takes the title and body
//! of its draft PR. A head with no draft PR has no text to squash under, so it is refused.

use std::path::Path;

use serde_json::Value;

use super::shared::{
  CommitMessage, GIT_READ_TIMEOUT, GIT_WRITE_TIMEOUT, LandOptions, LandRemote, ResolvedPrText, TaskLanding,
  commits_ahead, gh_json, resolve_pr_text,
};
use crate::git;
use crate::web_screenshots;

/// Squashes the branch's commits past `published` into one commit under the title and body of `options`. A branch of
/// one commit or a merge keeps its history. A branch of several commits needs both values.
pub(crate) async fn squash_landing(ctx: &TaskLanding, published: &str, options: &LandOptions) -> anyhow::Result<()> {
  let commits = commits_ahead(&ctx.worktree, published).await?;
  if commits.len() <= 1 {
    return Ok(());
  }
  let text = resolve_pr_text(&commits, options)?;
  if super::history::has_merge(&ctx.worktree, &format!("origin/{published}")).await? {
    return Ok(());
  }
  write_squash(&ctx.worktree, published, &commits, &text).await
}

/// Squashes a queued head that still holds several commits under the title and body of its draft PR. A head with no
/// draft PR is refused by name: the session must land it again with `--title` and `--body` or `--body-file`.
pub(crate) async fn squash_queued<R: LandRemote>(
  ctx: &TaskLanding,
  published: &str,
  pr_url: Option<&str>,
  remote: &R,
) -> anyhow::Result<()> {
  let commits = commits_ahead(&ctx.worktree, published).await?;
  if commits.len() <= 1 {
    return Ok(());
  }
  if super::history::has_merge(&ctx.worktree, &format!("origin/{published}")).await? {
    return Ok(());
  }
  let Some(pr_url) = pr_url else {
    anyhow::bail!(
      "task session {} has a queued head of {} commits ahead of {published} and no draft PR that names its squash \
       text; `charliebot land` must run again with --title and --body or --body-file",
      ctx.session_id,
      commits.len()
    );
  };
  let text = remote.pr_text(ctx, pr_url).await?;
  write_squash(&ctx.worktree, published, &commits, &text).await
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

/// Writes the squash commit of `commits` under `text` and moves the head to it. The tree is the head's tree, so the
/// change the branch makes stays the same.
async fn write_squash(
  worktree: &Path,
  published: &str,
  commits: &[CommitMessage],
  text: &ResolvedPrText,
) -> anyhow::Result<()> {
  let base_ref = format!("origin/{published}");
  let mut paragraphs = vec![text.title.trim().to_string()];
  let body = text.body.trim();
  if !body.is_empty() {
    paragraphs.push(body.to_string());
  }
  // `commits_ahead` lists the newest commit first; the message lists the squashed subjects oldest first.
  let subjects: Vec<String> = commits.iter().rev().map(|commit| format!("- {}", commit.subject)).collect();
  paragraphs.push(subjects.join("\n"));
  let views = view_trailers(commits, text);
  if !views.is_empty() {
    let lines: Vec<String> = views.iter().map(|view| format!("View: {view}")).collect();
    paragraphs.push(lines.join("\n"));
  }
  let (ok, tree, err) =
    git::git_stdout(worktree, &["rev-parse", "HEAD^{tree}"], GIT_READ_TIMEOUT, "git rev-parse").await;
  if !ok {
    anyhow::bail!("reading the head tree failed in {}: {err}", worktree.display());
  }
  // Each `-m` is one paragraph of the message, so no message file is written.
  let mut args = vec!["commit-tree", tree.as_str(), "-p", base_ref.as_str()];
  for paragraph in &paragraphs {
    args.extend(["-m", paragraph.as_str()]);
  }
  let (ok, sha, err) = git::git_stdout(worktree, &args, GIT_WRITE_TIMEOUT, "git commit-tree").await;
  if !ok {
    anyhow::bail!("writing the squash commit failed in {}: {err}", worktree.display());
  }
  let (ok, _, err) = git::git_stdout(worktree, &["reset", "-q", "--soft", &sha], GIT_WRITE_TIMEOUT, "git reset").await;
  if !ok {
    anyhow::bail!("moving the head to the squash commit {sha} failed in {}: {err}", worktree.display());
  }
  Ok(())
}

/// The `View:` values the squashed commits carry, each once, leaving out a value the title or body already carries.
fn view_trailers(commits: &[CommitMessage], text: &ResolvedPrText) -> Vec<String> {
  let carried = web_screenshots::view_lines_of_message(&format!("{}\n{}", text.title, text.body));
  let mut views: Vec<String> = Vec::new();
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
