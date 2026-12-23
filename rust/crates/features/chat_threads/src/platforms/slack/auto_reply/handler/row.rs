//! A row the run writes into its session log for a burst or a trigger, and the asker's name that rows and drafts show.

use anyhow::{Result, bail};
use charliebot_core::auto_reply_row::RowReason;
use charliebot_core::reply_to::Place;
use serde_json::Value;

use super::super::ts::SlackTs;
use super::context::Run;
use super::log::{self, SkippedRow};

/// The fields of a row that the run writes for a burst or a trigger. `user` is the asker's Slack id.
pub(super) struct RowOf<'a> {
  pub(super) channel: &'a str,
  pub(super) ts: SlackTs,
  pub(super) user: &'a str,
  pub(super) text: &'a str,
  pub(super) place: Place,
  pub(super) covered: &'a [SlackTs],
}

pub(super) async fn write_row(run: &Run<'_>, row: RowOf<'_>, reason: RowReason) -> Result<()> {
  let asker = asker_name(run, row.user).await?;
  log::write_skipped(
    run.features,
    run.session,
    SkippedRow {
      channel: row.channel,
      ts: row.ts,
      asker: &asker,
      text: row.text,
      place: row.place,
      reason,
      covered: row.covered,
    },
  )
  .await
}

/// The display name of a Slack user, which the rows and the drafts show.
pub(super) async fn asker_name(run: &Run<'_>, user: &str) -> Result<String> {
  let profile = run.pipeline.slack().user(user).await?;
  for field in ["/profile/display_name", "/profile/real_name", "/real_name"] {
    if let Some(name) =
      profile.pointer(field).and_then(Value::as_str).filter(|name| !name.is_empty())
    {
      return Ok(name.to_string());
    }
  }
  bail!("Slack user {user} has no display name")
}
