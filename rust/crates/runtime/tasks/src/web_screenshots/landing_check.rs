//! The screenshot check of a web page change, in the two readings that its callers share.
//!
//! The landing reading (`judge_landing`) serves `charliebot land` and the push hook. It reads the `screenshot_check` that
//! the landing recorded: the PR body the landing copied, one PNG of each window size that the body names, and a review
//! record that shows a read of each named screenshot by its path. The round reading (`judge_round`) serves an improve
//! round's merge and its pre-review: two PNGs of each window size in the evidence directory, and the review record that
//! its caller names.
//!
//! Both readings check the Demo and View lines. A web page change whose caller confirms it logging only, and which
//! `logging_only` finds logging only, needs none of that: it still counts as a web page change.

use std::path::{Path, PathBuf};

use anyhow::Context as _;
use charliebot_core::config::CharlieBotConfig;
use charliebot_services::RuntimeHooks;
use charliebot_services::backend::ReviewImageReads;
use serde::{Deserialize, Serialize};

use super::logging_only;
use super::review_reads;
use super::views;
use super::{
  ROUND_SHOTS_PER_SIZE, ViewLine, WebPagePath, check_body_structure, check_landing_views, check_pr_body,
  check_review_reads, check_screenshot_dir, landing_screenshot_tokens, named_screenshots,
};

/// The screenshot inputs of a landing, recorded as `screenshot_check` in `landing.json`. The queued push and the push hook
/// judge the change with the inputs that the first call judged, so the PR body is the copy that the landing wrote.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenshotCheck {
  /// The PR body that the landing judged, copied into the task session directory.
  pub body: Option<PathBuf>,
  /// The evidence directory that holds the Demo file and the screenshots that the body names by file name.
  pub evidence_dir: Option<PathBuf>,
  /// The review run's raw event stream (`agent.raw.ndjson`), which shows the reads of the named screenshots.
  pub review_record: Option<PathBuf>,
  /// Whether the caller confirmed that a logging-only change needs no screenshots.
  pub logging_only_confirmed: bool,
}

/// Whether the caller's confirmation exempts a web page change from its screenshots: the caller confirmed it, and every
/// page of `pages` changes only logging, comment or catch-binding lines in `base...head`. A confirmation without a base
/// revision cannot read the change, so it is refused.
pub async fn logging_only_exempt(
  worktree: &Path,
  base: Option<&str>,
  head: &str,
  pages: &[WebPagePath],
  confirmed: bool,
) -> anyhow::Result<bool> {
  if !confirmed || pages.is_empty() {
    return Ok(false);
  }
  let base = base.context("--confirm-logging-only-web-change needs --base, which names the change's diff")?;
  logging_only::is_logging_only(worktree, base, head, pages).await
}

/// The landing reading: judges a landing's web page change by the inputs its record holds, and returns the View lines that
/// the body names so the landing carries them into the commit. An exempt change returns none. The review run's backend
/// is the one its `metadata.json` names; its type's declared image reads say which record format the reads come from.
pub async fn judge_landing(
  worktree: &Path,
  base: &str,
  head: &str,
  pages: &[WebPagePath],
  check: &ScreenshotCheck,
  registry: &RuntimeHooks,
  cfg: &CharlieBotConfig,
) -> anyhow::Result<Vec<ViewLine>> {
  if pages.is_empty() || logging_only_exempt(worktree, Some(base), head, pages, check.logging_only_confirmed).await? {
    return Ok(Vec::new());
  }
  let body = check
    .body
    .as_deref()
    .map(|path| {
      std::fs::read_to_string(path)
        .with_context(|| format!("cannot read the landing's PR body copy {}", path.display()))
    })
    .transpose()?;
  let contract = check_pr_body(body.as_deref(), check.evidence_dir.as_deref())?;
  let record = check
    .review_record
    .as_deref()
    .context("the web page change needs the review run's agent.raw.ndjson, which the landing records")?;
  let dir = check.evidence_dir.as_deref().context("the web page change needs its evidence directory")?;
  let named: Vec<String> =
    landing_screenshot_tokens(body.as_deref().unwrap_or_default()).into_iter().map(str::to_string).collect();
  let metadata = review_reads::run_metadata(record)?;
  let backend = metadata.backend.context("the review run's metadata names no backend")?;
  let format = review_reads::declared_reads(registry, cfg, &backend)?;
  let reads = review_reads::read_paths(format, record, metadata.native_session_id.as_deref())?;
  check_review_reads(record, &reads, dir, &named)?;
  Ok(contract.views)
}

/// The round reading: judges an improve round's web page change by the evidence directory, the PR body and the review
/// record that the caller names. The body's Demo and View lines are checked as the landing reading checks them. A View
/// line's session is judged by the live sessions record that `live_sessions` names, or by the live server without one.
/// `review_format` is the image-read format that the review backend's type declares; the round's record names no run, so
/// a Codex review's thread id is the one its record's `thread.started` event names.
pub fn judge_round(
  dir: &Path,
  pr_body: &str,
  review_record: &Path,
  live_sessions: Option<&Path>,
  review_format: ReviewImageReads,
) -> anyhow::Result<()> {
  check_screenshot_dir(dir, ROUND_SHOTS_PER_SIZE, Some(pr_body))?;
  let (_, _, views) = check_body_structure(pr_body, Some(dir))?;
  match live_sessions {
    Some(record) => views::check_record_sessions(&views, record)?,
    None => check_landing_views(&views)?,
  }
  let thread_id = match review_format {
    ReviewImageReads::ViewImage => Some(review_reads::record_thread_id(review_record)?),
    ReviewImageReads::None | ReviewImageReads::ReadTool { .. } => None,
  };
  let reads = review_reads::read_paths(review_format, review_record, thread_id.as_deref())?;
  check_review_reads(review_record, &reads, dir, &named_screenshots(pr_body))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_confirmation_without_a_base_is_refused_when_the_change_has_pages() {
    let pages = vec![WebPagePath { path: "web/static/app.js".to_string(), undecided: None }];
    let worktree = Path::new(".");
    let refusal = futures_block(logging_only_exempt(worktree, None, "HEAD", &pages, true)).unwrap_err();
    assert!(refusal.to_string().contains("--base"), "{refusal:#}");
  }

  #[test]
  fn no_confirmation_or_no_page_is_never_exempt() {
    let pages = vec![WebPagePath { path: "web/static/app.js".to_string(), undecided: None }];
    let worktree = Path::new(".");
    assert!(!futures_block(logging_only_exempt(worktree, None, "HEAD", &pages, false)).unwrap());
    assert!(!futures_block(logging_only_exempt(worktree, None, "HEAD", &[], true)).unwrap());
  }

  /// Runs a future to completion on a runtime of the test's own.
  fn futures_block<T>(future: impl std::future::Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread().enable_all().build().expect("a runtime").block_on(future)
  }
}
