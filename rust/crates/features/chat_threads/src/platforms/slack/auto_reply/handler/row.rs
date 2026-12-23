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
  write_row_as(run, row, reason, &asker).await
}

/// `write_row` with the asker's name already resolved: the caller read the user object for its own check.
pub(super) async fn write_row_as(
  run: &Run<'_>,
  row: RowOf<'_>,
  reason: RowReason,
  asker: &str,
) -> Result<()> {
  log::write_skipped(
    run.features,
    run.session,
    SkippedRow {
      channel: row.channel,
      ts: row.ts,
      asker,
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
  display_name(user, &run.pipeline.slack().user(user).await?)
}

/// The display name a `users.info` user object gives `user`, for a caller that already read the object.
pub(super) fn display_name(user: &str, profile: &Value) -> Result<String> {
  for field in ["/profile/display_name", "/profile/real_name", "/real_name"] {
    if let Some(name) =
      profile.pointer(field).and_then(Value::as_str).filter(|name| !name.is_empty())
    {
      return Ok(name.to_string());
    }
  }
  bail!("Slack user {user} has no display name")
}
