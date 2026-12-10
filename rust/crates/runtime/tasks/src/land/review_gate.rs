//! The screenshot step of a landing. The first call judges the web page change that the landing carries, and records the
//! check's inputs in the landing record. The queued push judges the change again on the rebased head before it writes
//! `main`. A landing then writes the `charliebot/screenshots` status on its head commit when its origin is GitHub and the
//! host sets an App token command, because the gh gate reads that status only where the token command is set. On a
//! GitHub origin without the command, the landing prints `status_post::unset_line` instead. A web page change needs the
//! review run that lands it (`landing_caller::require_review_caller`).

use std::path::Path;

use anyhow::Context as _;
use charliebot_core::fsutil;
use charliebot_registry::Registry;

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
  let views = web_screenshots::judge_landing(&ctx.worktree, base_ref, "HEAD", &pages, &check).await?;
  Ok(FirstCall { views, check })
}

/// The queued push's check on the rebased head `head`: judges the web page change of `base_ref...head` by the inputs that the
/// first call recorded. A refusal stops the push, so `main` does not move.
pub(super) async fn recheck_queued(
  ctx: &TaskLanding,
  check: Option<&ScreenshotCheck>,
  base_ref: &str,
  head: &str,
) -> anyhow::Result<()> {
  let check =
    check.context("the landing record holds no screenshot check, so the queued push cannot judge its change")?;
  let changed = git::changed_paths(&ctx.worktree, &format!("{base_ref}...{head}")).await?;
  let pages = web_screenshots::web_page_paths(&ctx.worktree, Some(base_ref), head, &changed).await;
  web_screenshots::judge_landing(&ctx.worktree, base_ref, head, &pages, check).await?;
  Ok(())
}

/// Where the landing's `charliebot/screenshots` status goes. A status needs a GitHub origin, which names the head
/// commit, and the host's App token command, which mints the write's token.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum StatusRoute {
  /// The origin is not GitHub, so the landing names no commit status.
  NoGithub,
  /// The origin is GitHub and the host sets no App token command: the landing writes no status.
  Unset,
  /// The landing writes the status with this App token command.
  Write(String),
}

/// The status route of a landing. The origin decides whether a status applies; the host's config under `home` decides
/// whether the landing writes it.
pub(super) fn status_route(origin_on_github: bool, registry: &Registry, home: &Path) -> anyhow::Result<StatusRoute> {
  if !origin_on_github {
    return Ok(StatusRoute::NoGithub);
  }
  Ok(match registry.load_config(home)?.github.app_token_command {
    Some(command) => StatusRoute::Write(command),
    None => StatusRoute::Unset,
  })
}
