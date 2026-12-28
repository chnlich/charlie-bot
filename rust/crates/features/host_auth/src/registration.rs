//! The check of a `login` watch registration, and the fresh probe of a Tailscale check-mode host that it shares with the
//! cron gate.
//!
//! Such a host answers each new connection, once its approval has expired, with a new approval request. A registration
//! therefore opens a connection only when no open master answers it and the stored verdict does not already need the
//! user, and one lock per host keeps concurrent callers to one connection.

use std::collections::HashMap;
use std::future::{Future, ready};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use anyhow::Context;
use charliebot_compat::host_auth_page::LOGIN_ROW_PREFIX;
use charliebot_services::hooks::HostLogin;
use charliebot_services::host_row::READBACK_TIMEOUT_SEC;

use crate::attention::{Finding, RowState, classify_row_attention};
use crate::browser_login;
use crate::config::BrowserLoginConfig;
use crate::host_auth;
use crate::probe::{PROBE_TIMEOUT, ProbeStatus};
use crate::rows;
use crate::tailscale_borrow::Borrow;

// A probe of an expired login runs to its own limit, and the registration that waits for it must outlast that.
const _: () = assert!(PROBE_TIMEOUT.as_secs() < READBACK_TIMEOUT_SEC);

/// The fresh probes of one host: the lock that serializes them, and how many have stored a verdict.
#[derive(Default)]
struct HostProbes {
  lock: Arc<tokio::sync::Mutex<()>>,
  stored: AtomicU64,
}

/// The probes by state file and alias.
type ProbesByHost = HashMap<(PathBuf, String), Arc<HostProbes>>;
static PROBES: LazyLock<Mutex<ProbesByHost>> = LazyLock::new(Mutex::default);

/// The registration check of the row `id`. A login on a host outside `tailscale_hosts`, and every other row, runs the
/// row check. A login on a listed host answers with its host's verdict: from the open master when there is one, else
/// from the stored verdict when that needs the user, else from one fresh probe. A live Start of the login refuses that
/// probe with `Superseded`. Every probe's verdict is written to the state.
pub(crate) async fn watch_check<P, F>(
  state_path: &Path,
  config_path: &Path,
  logins: &[BrowserLoginConfig],
  tailscale_hosts: &[String],
  borrow: &Borrow,
  id: &str,
  probe: P,
) -> anyhow::Result<Option<(RowState, Finding)>>
where
  P: Fn(String) -> F + Clone + Send + 'static,
  F: Future<Output = io::Result<(i32, String)>> + Send,
{
  let listed = id
    .strip_prefix(LOGIN_ROW_PREFIX)
    .and_then(|name| logins.iter().find(|login| login.name == name))
    .and_then(|login| Some((login, login.host.as_ref()?)))
    .filter(|(_, alias)| tailscale_hosts.contains(alias));
  let Some((login, alias)) = listed else {
    return rows::check_row(state_path, config_path, logins, tailscale_hosts, id, false, probe)
      .await;
  };
  let bound = std::slice::from_ref(login);
  let context = || format!("browser login {:?}", login.name);
  host_auth::config_host_position(state_path, config_path, alias).with_context(context)?;
  if let Some((returncode, output)) = borrow.answer(&probe, alias).await.with_context(context)? {
    let borrowed = move |_alias: String| ready(Ok((returncode, output.clone())));
    let answer =
      host_auth::probe_alias_with(state_path, config_path, alias, bound, borrowed).await?;
    return verdict_answer(&answer.login).map(Some);
  }
  if let Some(stored) = stored_login(state_path, config_path, alias)?
    && stored.awaits_approval
  {
    return verdict_answer(&stored).map(Some);
  }
  if browser_login::live_attempt(&login.name).is_some() {
    return Ok(Some((classify_row_attention(Finding::Superseded), Finding::Superseded)));
  }
  let host =
    fresh_probe(state_path, config_path, alias, bound, probe, true).await.with_context(context)?;
  verdict_answer(&host).map(Some)
}

/// The record of `alias` after a probe over a new connection, one at a time per host. A caller that waited while another
/// probe stored a verdict takes that verdict. With `keep_needs_user`, a stored verdict that needs the user is the answer
/// too. The probe runs as a task, so its verdict is stored even when the caller goes away.
pub(crate) async fn fresh_probe<P, F>(
  state_path: &Path,
  config_path: &Path,
  alias: &str,
  logins: &[BrowserLoginConfig],
  probe: P,
  keep_needs_user: bool,
) -> anyhow::Result<HostLogin>
where
  P: Fn(String) -> F + Send + 'static,
  F: Future<Output = io::Result<(i32, String)>> + Send,
{
  let probes = Arc::clone(
    PROBES
      .lock()
      .expect("the probe map is never poisoned")
      .entry((state_path.to_path_buf(), listed_as(config_path, alias)))
      .or_default(),
  );
  let seen = probes.stored.load(Ordering::SeqCst);
  let guard = Arc::clone(&probes.lock).lock_owned().await;
  if let Some(stored) = stored_login(state_path, config_path, alias)?
    && (probes.stored.load(Ordering::SeqCst) != seen || (keep_needs_user && stored.awaits_approval))
  {
    return Ok(stored);
  }
  let (state_path, config_path) = (state_path.to_path_buf(), config_path.to_path_buf());
  let (alias, logins) = (alias.to_string(), logins.to_vec());
  tokio::spawn(async move {
    let _guard = guard;
    let answer =
      host_auth::probe_alias_with(&state_path, &config_path, &alias, &logins, probe).await?;
    probes.stored.fetch_add(1, Ordering::SeqCst);
    Ok(answer.login)
  })
  .await
  .context("the host probe task did not finish")?
}

/// The alias that lists the host which `alias` names, so every alias of one host shares its lock. An alias that the config
/// does not resolve stands for itself: its probe then fails.
fn listed_as(config_path: &Path, alias: &str) -> String {
  let hosts = host_auth::readable_ssh_hosts(config_path);
  hosts.as_ref().and_then(|hosts| hosts.listed_as(alias)).unwrap_or(alias).to_string()
}

/// The stored record of `alias`, or `None` when no probe has answered it.
fn stored_login(
  state_path: &Path,
  config_path: &Path,
  alias: &str,
) -> anyhow::Result<Option<HostLogin>> {
  let state = host_auth::read_state(state_path)?;
  let hosts = host_auth::readable_ssh_hosts(config_path);
  let logins = host_auth::host_logins(&state, hosts.as_ref())?;
  Ok(logins.into_iter().find(|login| login.alias == alias))
}

/// The row check answer that a host's verdict stands for.
fn verdict_answer(login: &HostLogin) -> anyhow::Result<(RowState, Finding)> {
  let verdict = ProbeStatus::from_word(&login.status)
    .with_context(|| format!("no probe verdict is named {:?}", login.status))?;
  let finding = Finding::Probe(verdict);
  Ok((classify_row_attention(finding), finding))
}
