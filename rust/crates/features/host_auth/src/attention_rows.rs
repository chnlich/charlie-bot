//! The rows that `/home` lists as broken logins: the `/host-auth` table's rows that need the user or are broken.

use charliebot_services::host_row::AttentionRow;
use time::OffsetDateTime;

use crate::attention::RowState;
use crate::config::BrowserLoginConfig;
use crate::host_auth::State;
use crate::rows::config_order;

/// The table's rows that need the user or are broken, the rows [`crate::rows::summary`] names, in config order, with no
/// live probe.
pub fn attention(
  state: &State,
  logins: &[BrowserLoginConfig],
  now: OffsetDateTime,
) -> anyhow::Result<Vec<AttentionRow>> {
  Ok(
    config_order(state, logins, now)?
      .into_iter()
      .filter(|row| matches!(row.state, RowState::NeedsUser | RowState::Broken))
      .map(|row| AttentionRow {
        label: row.label().to_string(),
        id: row.id,
        state: row.state,
        detail: row.detail,
      })
      .collect(),
  )
}
