//! The host readers that other features reach through the registry. The cron gate and the Waiting on you read consume
//! the login records, and the gate runs the probe before a fire. The row readers serve the login catalog and the one
//! row check that `/host-auth` and the write-time login gate both run, and the check of a `login` watch registration.

use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};

use charliebot_services::FeatureContext;
use charliebot_services::hooks::HostLogin;
use charliebot_services::hooks::HostRowReaders;
use charliebot_services::host_row::{AttentionRow, Finding, HostLoginRow, RowState};
use futures_util::future::BoxFuture;

use crate::attention_rows;
use crate::config::{self, BrowserLoginConfig};
use crate::host_auth;
use crate::probe::probe_host_fresh;
use crate::registration;
use crate::rows;
use crate::tailscale_borrow::Borrow;
use crate::timestamps;

/// The state file of the profile that `features` serves.
fn state_path(features: &FeatureContext) -> anyhow::Result<PathBuf> {
  Ok(features.config.get()?.charliebot_home.join(host_auth::STATE_FILENAME))
}

/// The login records of the probed hosts. An unreadable state file is an error, not an empty list.
pub fn host_logins(features: &FeatureContext) -> anyhow::Result<Vec<HostLogin>> {
  let state = host_auth::read_state(&state_path(features)?)?;
  let ssh_hosts = host_auth::readable_ssh_hosts(&host_auth::ssh_config_path());
  host_auth::host_logins(&state, ssh_hosts.as_ref())
}

/// The host's record from a probe of `alias` now over a new connection. The verdict is written into the state, and a
/// verdict that approves the host records the approval on its bound login.
pub fn probe_alias_now<'a>(
  features: &'a FeatureContext,
  alias: &'a str,
) -> BoxFuture<'a, anyhow::Result<HostLogin>> {
  Box::pin(async move {
    let state_path = state_path(features)?;
    let cfg = features.config.get()?;
    let logins = config::browser_logins(&cfg)?;
    let config_path = host_auth::ssh_config_path();
    if host_auth::check_mode_hosts(&cfg, &config_path).iter().any(|host| host == alias) {
      return registration::fresh_probe(
        &state_path,
        &config_path,
        alias,
        &logins,
        probe_host_fresh,
        false,
      )
      .await;
    }
    let answer =
      host_auth::probe_alias_with(&state_path, &config_path, alias, &logins, probe_host_fresh)
        .await?;
    Ok(answer.login)
  })
}

/// The configured login rows with their cached state and approval time. A read probes nothing.
pub fn host_login_rows(features: &FeatureContext) -> anyhow::Result<Vec<HostLoginRow>> {
  let state = host_auth::read_state(&state_path(features)?)?;
  let cfg = features.config.get()?;
  let ssh_hosts = host_auth::readable_ssh_hosts(&host_auth::ssh_config_path());
  rows::catalog(
    &state,
    ssh_hosts.as_ref(),
    &config::browser_logins(&cfg)?,
    &config::tailscale_check_hosts(&cfg),
    timestamps::utc_now(),
  )
}

/// The `/host-auth` rows that need the user or are broken, from the cached state. A read probes nothing.
pub fn host_attention_rows(features: &FeatureContext) -> anyhow::Result<Vec<AttentionRow>> {
  let state = host_auth::read_state(&state_path(features)?)?;
  let cfg = features.config.get()?;
  let ssh_hosts = host_auth::readable_ssh_hosts(&host_auth::ssh_config_path());
  let logins = config::browser_logins(&cfg)?;
  attention_rows::attention(&state, ssh_hosts.as_ref(), &logins, timestamps::utc_now())
}

/// The row check that the registry serves: `check_with` on this profile's state and the live single-host probe.
pub fn host_row_check<'a>(
  features: &'a FeatureContext,
  id: &'a str,
) -> BoxFuture<'a, anyhow::Result<Option<(RowState, Finding)>>> {
  Box::pin(async move {
    let cfg = features.config.get()?;
    let logins = config::browser_logins(&cfg)?;
    let tailscale = host_auth::check_mode_hosts(&cfg, &host_auth::ssh_config_path());
    check_with(
      &state_path(features)?,
      &host_auth::ssh_config_path(),
      &logins,
      &tailscale,
      id,
      probe_host_fresh,
    )
    .await
  })
}

/// The row check of `id`, with `probe` as the single-host probe. The registry's reader runs this check, and so does the
/// `/host-auth` route: both answer through `rows::check_row`.
pub async fn check_with<P, F>(
  state_path: &Path,
  config_path: &Path,
  logins: &[BrowserLoginConfig],
  tailscale_hosts: &[String],
  id: &str,
  probe: P,
) -> anyhow::Result<Option<(RowState, Finding)>>
where
  P: Fn(String) -> F,
  F: Future<Output = io::Result<(i32, String)>>,
{
  rows::check_row(state_path, config_path, logins, tailscale_hosts, id, false, probe).await
}

/// The check that a `login` watch registration runs: [`registration::watch_check`] on this profile.
pub fn host_watch_check<'a>(
  features: &'a FeatureContext,
  id: &'a str,
) -> BoxFuture<'a, anyhow::Result<Option<(RowState, Finding)>>> {
  Box::pin(async move {
    let cfg = features.config.get()?;
    let tailscale = host_auth::check_mode_hosts(&cfg, &host_auth::ssh_config_path());
    registration::watch_check(
      &state_path(features)?,
      &host_auth::ssh_config_path(),
      &config::browser_logins(&cfg)?,
      &tailscale,
      &Borrow::new(&tailscale),
      id,
      probe_host_fresh,
    )
    .await
  })
}

/// The row readers that `register` hands to the registry.
pub fn host_row_readers() -> HostRowReaders {
  HostRowReaders {
    rows: host_login_rows,
    attention: host_attention_rows,
    check: host_row_check,
    watch_check: host_watch_check,
  }
}

#[cfg(test)]
mod tests {
  use std::fs;

  use super::*;
  use crate::probe::ProbeStatus;
  use crate::test_support::round_slot_lock;

  const CONFIG: &str = "Host gpu-box-2\n  HostName gpu-box-2.example.internal\n";
  const CHECK_OUTPUT: &str = "# Tailscale SSH requires an additional check.\nTo authenticate, visit: https://login.example.net/a\n";

  #[tokio::test]
  async fn the_registry_check_answers_what_the_row_check_answers_and_names_its_probe_finding() {
    let _slot_lock = round_slot_lock().lock().await;
    let dir = tempfile::tempdir().expect("a temporary home");
    let config = dir.path().join("ssh_config");
    fs::write(&config, CONFIG).expect("the config writes");
    let state_path = dir.path().join("state.json");
    let probe = |_alias: String| async { Ok::<_, io::Error>((1, CHECK_OUTPUT.to_string())) };

    let registry = check_with(&state_path, &config, &[], &[], "host:gpu-box-2", probe)
      .await
      .expect("the check answers");
    let row_check =
      rows::check_row(&state_path, &config, &[], &[], "host:gpu-box-2", false, probe).await;
    let row_check = row_check.expect("the check answers");
    assert_eq!(registry, row_check, "the registry reader and the row route share one check");
    assert_eq!(
      registry,
      Some((RowState::NeedsUser, Finding::Probe(ProbeStatus::NeedsInteractiveAuth))),
      "a host row answers the finding of its probe"
    );
    let absent = check_with(&state_path, &config, &[], &[], "login:nobody", probe)
      .await
      .expect("the check answers");
    assert_eq!(absent, None, "a login the table lacks has no check");
  }
}
