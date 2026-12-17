//! The screenshot step of a landing. The first call judges the web page change that the landing carries, and records the
//! check's inputs in the landing record. The queued push judges the change again on the rebased head before it writes
//! `main`. A landing then writes the `charliebot/screenshots` status on its head commit when its origin is the
//! CharlieBot repository and the host sets an App token command, because the gh gate reads that status only on that
//! repository. On the CharlieBot repository without the command, the landing prints `status_post::unset_line`; on any
//! other GitHub origin it prints `status_post::no_reader_line`. The status route and its token come from
//! `write_credential`. A web page change needs the review run that lands it (`landing_caller::require_review_caller`).

use std::path::Path;

use anyhow::Context as _;
use charliebot_core::fsutil;
use charliebot_services::RuntimeHooks;

use super::shared::{LandOptions, TaskLanding};
use crate::git;
use crate::landing_caller::require_review_caller;
use crate::web_screenshots::{self, ScreenshotCheck, ViewLine};

/// The environment variable that names the landing record for the push hook (`dev/git-hooks/pre-push`). Only the queued
/// push of a landing sets it.
pub const SCREENSHOTS_LANDING_ENV: &str = "CHARLIEBOT_SCREENSHOTS_LANDING";

/// The copy of the PR body that a landing judged, kept in the task session directory.
const LANDING_BODY_NAME: &str = "landing-body.md";

/// What the first call's screenshot step leaves: the View lines that the body names, and the check's inputs.
pub(super) struct FirstCall {
  pub(super) views: Vec<ViewLine>,
  pub(super) check: ScreenshotCheck,
}

/// The first call's screenshot step. A web page change needs the review run that lands it; its body and screenshots pass
/// the landing reading. `pr_body` is the body the landing judges, or `None` when it has none. The body is copied into the
/// session directory, where the queued push reads it again.
pub(super) async fn first_call(
  ctx: &TaskLanding,
  home: &Path,
  base_ref: &str,
  pr_body: Option<String>,
  options: &LandOptions,
  registry: &RuntimeHooks,
) -> anyhow::Result<FirstCall> {
  let pages = web_screenshots::range_web_pages(&ctx.worktree, base_ref).await?;
  let review_record =
    if pages.is_empty() { None } else { Some(require_review_caller(home, options.caller_run_token.as_deref())?) };
  let body = match pr_body {
    Some(text) => {
      let path = ctx.session_dir.join(LANDING_BODY_NAME);
      fsutil::atomic_write_text(&path, &text).map_err(|error| anyhow::anyhow!("{}: {error}", path.display()))?;
      Some(path)
    }
    None => None,
  };
  let check = ScreenshotCheck {
    body,
    evidence_dir: options.evidence_dir.clone(),
    review_record,
    logging_only_confirmed: options.logging_only_confirmed,
  };
  let cfg = registry.load_config(home)?;
  let views = web_screenshots::judge_landing(&ctx.worktree, base_ref, "HEAD", &pages, &check, registry, &cfg).await?;
  Ok(FirstCall { views, check })
}

/// The queued push's check on the rebased head `head`: judges the web page change of `base_ref...head` by the inputs that the
/// first call recorded. A refusal stops the push, so `main` does not move.
pub(super) async fn recheck_queued(
  ctx: &TaskLanding,
  check: Option<&ScreenshotCheck>,
  base_ref: &str,
  head: &str,
  registry: &RuntimeHooks,
  home: &Path,
) -> anyhow::Result<()> {
  let check =
    check.context("the landing record holds no screenshot check, so the queued push cannot judge its change")?;
  let changed = git::changed_paths(&ctx.worktree, &format!("{base_ref}...{head}")).await?;
  let pages = web_screenshots::web_page_paths(&ctx.worktree, Some(base_ref), head, &changed).await;
  let cfg = registry.load_config(home)?;
  web_screenshots::judge_landing(&ctx.worktree, base_ref, head, &pages, check, registry, &cfg).await?;
  Ok(())
}
