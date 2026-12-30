//! The lines `charliebot land` shows the review run and the manager beside its record: on stderr, since stdout carries
//! only the JSON landing record, and, for a head that lands without a review, as a comment on the landing's pull
//! request. Nothing here is stored.

use std::path::Path;

use charliebot_core::github_rest::issue_comments_path;

use super::shared::{gh_stdout, parse_pr_url};

#[cfg(test)]
thread_local! {
  /// The lines this test thread was shown: each printed line, and each comment as `comment <url>: <line>`.
  pub(super) static SHOWN: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

pub(super) fn say(line: &str) {
  eprintln!("{line}");
  #[cfg(test)]
  SHOWN.with(|shown| shown.borrow_mut().push(line.to_string()));
}

/// Prints `line` and posts it on the pull request, when the landing has one. The landing is already queued, so a
/// comment that GitHub refuses only warns.
pub(super) async fn announce(worktree: &Path, pr_url: Option<&str>, line: &str) {
  say(line);
  let Some(url) = pr_url else { return };
  #[cfg(test)]
  SHOWN.with(|shown| shown.borrow_mut().push(format!("comment {url}: {line}")));
  if cfg!(test) {
    return;
  }
  if let Err(error) = post_comment(worktree, url, line).await {
    eprintln!("the pull request comment `{line}` was not posted on {url}: {error:#}");
  }
}

async fn post_comment(worktree: &Path, url: &str, line: &str) -> anyhow::Result<()> {
  let (repo, number) = parse_pr_url(url)?;
  let comments = issue_comments_path(&repo, number);
  gh_stdout(worktree, &["api", &comments, "-X", "POST", "-f", &format!("body={line}")]).await?;
  Ok(())
}
