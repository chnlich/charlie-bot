//! The age rule of a stored `ok`. A Tailscale check-mode host's stored `ok` that has aged past the probe interval and
//! could not be renewed reads unchecked, shown as Unknown.

use anyhow::Context;
use serde_json::{Map, Value};
use time::{Duration, OffsetDateTime};

use crate::attention::RowState;
use crate::host_auth::{self, PROBE_INTERVAL_SEC};
use crate::probe::ProbeStatus;
use crate::row::Row;
use crate::tailscale_borrow::SKIP_REASON_KEY;
use crate::timestamps;

/// The detail of a row whose stored `ok` could not be renewed.
const STALE_OK_DETAIL: &str =
  "No open ssh connection to check this login with. The last answer was ok.";

/// Whether the entry's `ok` is too old to stand: it is older than the probe interval, and the last round could not renew
/// it because the host, a Tailscale check-mode one, had no open master.
fn stale_ok(entry: &Map<String, Value>, now: OffsetDateTime) -> anyhow::Result<bool> {
  if !entry.contains_key(SKIP_REASON_KEY)
    || host_auth::opt_str(entry, "status")? != Some(ProbeStatus::Ok.as_str())
  {
    return Ok(false);
  }
  let probed =
    host_auth::opt_str(entry, "last_probe_at")?.context("an ok host has no probe time")?;
  Ok(now - timestamps::parse(probed)? > Duration::seconds(PROBE_INTERVAL_SEC))
}

/// Turn a row whose host's `ok` is too old to stand into an unchecked one.
pub(crate) fn mark_stale(
  row: &mut Row,
  entry: &Map<String, Value>,
  now: OffsetDateTime,
) -> anyhow::Result<()> {
  if stale_ok(entry, now)? {
    row.state = RowState::Unchecked;
    row.detail = STALE_OK_DETAIL.to_string();
    row.stale = true;
  }
  Ok(())
}
